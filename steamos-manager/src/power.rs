/*
 * Copyright © 2023 Collabora Ltd.
 * Copyright © 2024 Valve Software
 *
 * SPDX-License-Identifier: MIT
 */

use anyhow::{Error, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use nix::errno::Errno;
use num_enum::TryFromPrimitive;
use serde::Deserialize;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Debug;
use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use strum::{Display, EnumIter, EnumString, VariantNames};
use tokio::fs::{self, File, read_dir, read_to_string, try_exists};
use tokio::io::{AsyncWriteExt, ErrorKind, Interest};
use tokio::net::unix::pipe;
#[cfg(not(test))]
use tokio::sync::OnceCell;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{Mutex, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval};
use tokio_stream::StreamExt;
use tracing::{debug, error, info, warn};
use zbus::names::OwnedBusName;
use zbus::proxy::CacheProperties;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue};
use zbus::{Connection, ObjectServer, fdo};

use crate::daemon::is_root;
use crate::error::{to_zbus_error, to_zbus_fdo_error};
use crate::gpu::{
    AMDGPU_HWMON_NAME, GpuPerformanceLevel, GpuPerformanceLevelDriver, gpu_performance_level_driver,
};
use crate::hardware::{
    CustomPerformanceProfile, FanControlState, OptionalRangeConfig, PlatformProfileDriverConfig,
    device_config,
};
use crate::manager::MANAGER_PATH;
use crate::manager::root::RootManagerProxy;
use crate::manager::user::TdpLimit1;
use crate::platform::scx_config;
use crate::proxy::TdpLimit1Proxy;
use crate::sysfs::{SysfsWritten, find_sysdir, sysfs_queued_write};
use crate::systemd::{
    EnableState, JobMode, Login1ManagerProxy, PrepareForSleep, PrepareForSleepStream, SystemdUnit,
};
#[cfg(test)]
use crate::testing;
use crate::{
    ArcMutexBox, SerialOrderValidator, Service, path, session_connection, system_connection,
    write_synced,
};

#[cfg(not(test))]
const HWMON_PREFIX: &str = "/sys/class/hwmon";
#[cfg(test)]
pub const HWMON_PREFIX: &str = "hwmon";

const CPU_PREFIX: &str = "/sys/devices/system/cpu";
const CPUFREQ_PREFIX: &str = "cpufreq";
const CPUFREQ_BOOST_SUFFIX: &str = "boost";
const INTEL_PSTATE_PREFIX: &str = "intel_pstate";
const INTEL_PSTATE_NO_TURBO_SUFFIX: &str = "no_turbo";

const CPU0_NAME: &str = "policy0";
const CPU_POLICY_NAME: &str = "policy";

const CPU_SCALING_GOVERNOR_SUFFIX: &str = "scaling_governor";
const CPU_SCALING_AVAILABLE_GOVERNORS_SUFFIX: &str = "scaling_available_governors";

const CPU_SCALING_MAX_FREQ_SUFFIX: &str = "scaling_max_freq";
const CPU_SCALING_MIN_FREQ_SUFFIX: &str = "scaling_min_freq";

const LAVD_PATH: &str = "/usr/bin/scx_lavd";

const PLATFORM_PROFILE_PREFIX: &str = "/sys/class/platform-profile";

const TDP_LIMIT1: &str = "power1_cap";
const TDP_LIMIT2: &str = "power2_cap";

#[cfg(not(test))]
const SB_PATHS: &[&str] = &[
    "/sys/class/power_supply",
    "/sys/bus/platform/drivers/acpi-battery/PNP0C0A:00/firmware_node/power_supply",
    "/sys/bus/acpi/drivers/battery/PNP0C0A:00/power_supply",
];
#[cfg(test)]
const SB_PATHS: &[&str] = &["power_supply", "power_supply_legacy"];
pub const BATTERY_DEFAULT_SUGGESTED_MINIMUM_LIMIT: i32 = 10;
const SB_LIMIT_PATH: &str = "charge_control_end_threshold";
const SB_CHARGE_TYPES_PATH: &str = "charge_types";
const CHARGE_TYPE_LONG_LIFE: &str = "Long_Life";
const CHARGE_TYPE_STANDARD: &str = "Standard";
const CHARGE_TYPES_POLL_INTERVAL: Duration = Duration::from_secs(30);

#[cfg(not(test))]
static PLATFORM_PROFILE: OnceCell<ArcMutexBox<dyn PlatformProfileDriver>> = OnceCell::const_new();

#[derive(Display, EnumString, Hash, Eq, PartialEq, Debug, Copy, Clone)]
#[strum(serialize_all = "lowercase")]
pub enum CPUScalingGovernor {
    Conservative,
    OnDemand,
    UserSpace,
    PowerSave,
    Performance,
    SchedUtil,
}

#[derive(Display, EnumIter, EnumString, Hash, Eq, PartialEq, Debug, Copy, Clone)]
#[strum(serialize_all = "lowercase")]
pub enum CpuScheduler {
    None,
    LAVD,
}

pub(crate) struct CpuSchedulerManager<'dbus> {
    scx_unit: Option<SystemdUnit<'dbus>>,
    current: CpuScheduler,
}

#[derive(PartialEq, Debug, Copy, Clone)]
enum CpuBoostDriver {
    IntelPstate,
    CpuFreq,
}

#[derive(Display, EnumString, PartialEq, Debug, Copy, Clone, TryFromPrimitive)]
#[strum(ascii_case_insensitive)]
#[repr(u32)]
pub enum CPUBoostState {
    #[strum(
        to_string = "disabled",
        serialize = "off",
        serialize = "disable",
        serialize = "0"
    )]
    Disabled = 0,
    #[strum(
        to_string = "enabled",
        serialize = "on",
        serialize = "enable",
        serialize = "1"
    )]
    Enabled = 1,
}

async fn new_platform_profile_driver() -> Result<Box<dyn PlatformProfileDriver>> {
    let config = device_config().await?;
    let config = config
        .as_ref()
        .and_then(|device_config| device_config.performance_profile.as_ref())
        .ok_or(anyhow!("No platform profile driver configured"))?;

    match &config.driver {
        PlatformProfileDriverConfig::PowerStation => Ok(Box::new(power_station_profile_manager())),
        PlatformProfileDriverConfig::Acpi { name } => {
            Ok(Box::new(AcpiPlatformProfileDriver::new(name).await?))
        }
        PlatformProfileDriverConfig::Custom { profiles } => Ok(Box::new(
            CustomPlatformProfileDriver::new(profiles, Some(config.suggested_default.clone()))
                .await?,
        )),
    }
}

pub(crate) async fn platform_profile_driver() -> Result<ArcMutexBox<dyn PlatformProfileDriver>> {
    #[cfg(not(test))]
    let once = &PLATFORM_PROFILE;
    #[cfg(test)]
    let once = &testing::current().platform_profile_driver;

    let driver = once
        .get_or_try_init::<Error, _, _>(async || {
            let driver = new_platform_profile_driver().await?;
            Ok(Arc::new(Mutex::new(driver)))
        })
        .await?;
    Ok(driver.clone())
}

#[derive(Deserialize, Display, EnumString, VariantNames, PartialEq, Debug, Clone)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum TdpLimitingMethod {
    AmdgpuHwmon,
    FirmwareAttribute,
    RemoteInterface,
    PowerStation,
    // Explicitly opts a device out of TDP limiting entirely
    None,
}

#[derive(Debug)]
struct AmdgpuHwmonTdpLimitManager {
    performance_profile: Option<String>,
    platform_profile_driver: Option<ArcMutexBox<dyn PlatformProfileDriver>>,
}

#[derive(Debug)]
struct FirmwareAttributeLimitManager {
    attribute: String,
    performance_profile: Option<String>,
    platform_profile_driver: Option<ArcMutexBox<dyn PlatformProfileDriver>>,
}

#[derive(Debug)]
struct RemoteInterfaceLimitManager<'proxy> {
    connection: Connection,
    proxy: Option<TdpLimit1Proxy<'proxy>>,
}

#[derive(Debug)]
pub(crate) struct PowerStationTdpLimitManager {
    gpu_card_path: StdMutex<Option<String>>,
    platform_profile_name: Option<String>,
    performance_profile: Option<String>,
}

#[async_trait]
pub(crate) trait TdpLimitManager: Send + Sync {
    async fn get_tdp_limit(&self) -> Result<u32>;
    async fn set_tdp_limit(&self, limit: u32) -> Result<()>;
    async fn get_tdp_limit_range(&self) -> Result<RangeInclusive<u32>>;

    async fn is_active(&self) -> Result<bool> {
        Ok(true)
    }

    fn needs_root(&self) -> bool {
        true
    }

    async fn set_proxy(&mut self, _proxy: Option<(OwnedBusName, OwnedObjectPath)>) -> Result<()> {
        Ok(())
    }
}

pub(crate) async fn tdp_limit_manager() -> Result<Box<dyn TdpLimitManager>> {
    let connection = system_connection().await?;
    let config = device_config().await?;
    if let Some(config) = config.as_ref().and_then(|config| config.tdp_limit.as_ref()) {
        Ok(match &config.method {
            TdpLimitingMethod::FirmwareAttribute => {
                let Some(ref firmware_attribute) = config.firmware_attribute else {
                    bail!("Firmware attribute TDP limiting method not configured");
                };
                Box::new(FirmwareAttributeLimitManager {
                    attribute: firmware_attribute.attribute.clone(),
                    performance_profile: firmware_attribute.performance_profile.clone(),
                    platform_profile_driver: platform_profile_driver().await.ok(),
                })
            }
            TdpLimitingMethod::AmdgpuHwmon => Box::new(AmdgpuHwmonTdpLimitManager {
                performance_profile: config.performance_profile.clone(),
                platform_profile_driver: platform_profile_driver().await.ok(),
            }),
            TdpLimitingMethod::RemoteInterface => Box::new(RemoteInterfaceLimitManager {
                connection,
                proxy: None,
            }),
            TdpLimitingMethod::PowerStation => Box::new(PowerStationTdpLimitManager {
                gpu_card_path: StdMutex::new(None),
                platform_profile_name: config
                    .firmware_attribute
                    .as_ref()
                    .map(|config| config.attribute.clone()),
                performance_profile: config
                    .firmware_attribute
                    .as_ref()
                    .and_then(|config| config.performance_profile.clone())
                    .or_else(|| config.performance_profile.clone()),
            }),
            TdpLimitingMethod::None => bail!("TDP limiting disabled by device configuration"),
        })
    } else {
        Ok(Box::new(RemoteInterfaceLimitManager {
            connection,
            proxy: None,
        }))
    }
}

pub(crate) struct TdpManagerService {
    proxy: RootManagerProxy<'static>,
    session: Connection,
    channel: UnboundedReceiver<TdpManagerCommand>,
    download_set: JoinSet<String>,
    download_handles: HashMap<String, u32>,
    download_mode_limit: Option<NonZeroU32>,
    download_mode_fan_speed: Option<NonZeroU32>,
    previous_limit: Option<NonZeroU32>,
    manager: Box<dyn TdpLimitManager>,
    restart_fan_control_service: bool,
}

#[derive(Debug)]
pub(crate) enum TdpManagerCommand {
    SetTdpLimit(u32),
    GetTdpLimit(oneshot::Sender<Result<u32>>),
    GetTdpLimitRange(oneshot::Sender<Result<RangeInclusive<u32>>>),
    IsActive(oneshot::Sender<Result<bool>>),
    UpdateDownloadMode,
    EnterDownloadMode(String, oneshot::Sender<Result<Option<OwnedFd>>>),
    ListDownloadModeHandles(oneshot::Sender<HashMap<String, u32>>),
    SetProxy(
        Option<(OwnedBusName, OwnedObjectPath)>,
        oneshot::Sender<Result<()>>,
    ),
}

#[derive(Deserialize, Display, EnumString, VariantNames, PartialEq, Debug, Clone, Default)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub(crate) enum BatteryChargeLimitMethod {
    #[default]
    AcpiSb,
    /// Battery health mode in `charge_types`, e.g. acer-wmi-battery, where
    /// firmware fixes the `Long_Life` limit at `long_life_limit`. Applied by
    /// `ChargeTypesLimitService`.
    ChargeTypes {
        long_life_limit: i32,
    },
    HwmonAttribute {
        hwmon: String,
        attribute: String,
    },
}

async fn read_cpu_sysfs_contents<S: AsRef<Path>>(suffix: S) -> Result<String> {
    let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX).join(CPU0_NAME);
    fs::read_to_string(base.join(suffix.as_ref()))
        .await
        .map_err(|message| anyhow!("Error opening sysfs file for reading {message}"))
}

#[derive(Clone, Deserialize, Debug)]
pub(crate) struct CpuFreqRange {
    pub policy: u32,
    #[serde(flatten)]
    pub range: OptionalRangeConfig<u32>,
}

impl CpuFreqRange {
    async fn write_sysfs_contents(self: &CpuFreqRange) -> Result<()> {
        let base = path(CPU_PREFIX)
            .join(CPUFREQ_PREFIX)
            .join(format!("policy{}", self.policy));

        if let Some(max) = self.range.max {
            write_synced(
                base.join(CPU_SCALING_MAX_FREQ_SUFFIX),
                max.to_string().as_bytes(),
            )
            .await
            .inspect_err(|message| error!("Error writing to sysfs file: {message}"))?;
        }

        if let Some(min) = self.range.min {
            write_synced(
                base.join(CPU_SCALING_MIN_FREQ_SUFFIX),
                min.to_string().as_bytes(),
            )
            .await
            .inspect_err(|message| error!("Error writing to sysfs file: {message}"))?;
        }

        Ok(())
    }
}

async fn write_cpu_governor_sysfs_contents(contents: String) -> Result<()> {
    // Iterate over all policyX paths
    let mut dir = read_dir(path(CPU_PREFIX).join(CPUFREQ_PREFIX)).await?;
    let mut wrote_stuff = false;
    loop {
        let Some(entry) = dir.next_entry().await? else {
            ensure!(
                wrote_stuff,
                "No data written, unable to find any policyX sysfs paths"
            );
            return Ok(());
        };
        let file_name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("Unable to convert path to string"))?;
        if !file_name.starts_with(CPU_POLICY_NAME) {
            continue;
        }
        let base = entry.path();
        // Write contents to each one
        wrote_stuff = true;
        write_synced(base.join(CPU_SCALING_GOVERNOR_SUFFIX), contents.as_bytes())
            .await
            .inspect_err(|message| error!("Error writing to sysfs file: {message}"))?;
    }
}

pub(crate) async fn get_available_cpu_scaling_governors() -> Result<Vec<CPUScalingGovernor>> {
    let contents = read_cpu_sysfs_contents(CPU_SCALING_AVAILABLE_GOVERNORS_SUFFIX).await?;
    // Get the list of supported governors from cpu0
    let mut result = Vec::new();

    let words = contents.split_whitespace();
    for word in words {
        match CPUScalingGovernor::from_str(word) {
            Ok(governor) => result.push(governor),
            Err(message) => warn!("Error parsing governor {message}"),
        }
    }

    Ok(result)
}

pub(crate) async fn get_cpu_scaling_governor() -> Result<CPUScalingGovernor> {
    // get the current governor from cpu0 (assume all others are the same)
    let contents = read_cpu_sysfs_contents(CPU_SCALING_GOVERNOR_SUFFIX).await?;

    let contents = contents.trim();
    CPUScalingGovernor::from_str(contents).map_err(|message| {
        anyhow!(
            "Error converting CPU scaling governor sysfs file contents to enumeration: {message}"
        )
    })
}

pub(crate) async fn set_cpu_scaling_governor(governor: CPUScalingGovernor) -> Result<()> {
    // Set the given governor on all cpus
    let name = governor.to_string();
    write_cpu_governor_sysfs_contents(name).await
}

impl<'dbus> CpuSchedulerManager<'dbus> {
    pub async fn new() -> Result<CpuSchedulerManager<'dbus>> {
        let connection = system_connection().await?;
        // Try to create a SystemdUnit for scx.service; if systemd isn't available in the
        // test DBus environment, treat the service as not installed instead of failing.

        // Load config for scx from the platform config.
        let config = scx_config().await;
        
        let scx_unit = match SystemdUnit::new(&connection, &config.scx_service).await {
            Ok(u) => Some(u),
            Err(e) => {
                warn!("Could not create SystemdUnit for {}: {e}", &config.scx_service);
                None
            }
        };

        let current = if let Some(ref u) = scx_unit {
            match u.enabled().await {
                Ok(EnableState::Enabled) => CpuScheduler::LAVD,
                _ => CpuScheduler::None,
            }
        } else {
            CpuScheduler::None
        };

        Ok(CpuSchedulerManager { scx_unit, current })
    }

    pub async fn is_supported() -> Result<bool> {
        if try_exists(path(LAVD_PATH)).await? {
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) async fn get_available_cpu_schedulers(&self) -> Result<Vec<CpuScheduler>> {
        let mut list = vec![CpuScheduler::None];
        if self.scx_unit.is_some() {
            list.push(CpuScheduler::LAVD);
        }
        Ok(list)
    }

    pub(crate) async fn get_cpu_scheduler(&self) -> Result<CpuScheduler> {
        Ok(self.current)
    }

    pub(crate) async fn set_cpu_scheduler(&mut self, scheduler: CpuScheduler) -> Result<()> {
        if self.current == scheduler {
            return Ok(());
        }

        match scheduler {
            CpuScheduler::None => {
                // Stop the scx service if it's installed
                if let Some(unit) = &self.scx_unit {
                    unit.stop(JobMode::Fail).await?;
                }
                self.current = CpuScheduler::None;
            }
            CpuScheduler::LAVD => {
                // Start the scx service if it's installed
                if let Some(unit) = &self.scx_unit {
                    unit.start(JobMode::Fail).await?;
                    self.current = CpuScheduler::LAVD;
                } else {
                    // service not present; remain at None
                    bail!("Cannot set CPU scheduler to LAVD; no scx systemd unit installed");
                }
            }
        }
        Ok(())
    }
}

async fn find_cpu_boost_driver() -> Result<(PathBuf, CpuBoostDriver)> {
    // Try cpufreq path first
    let cpufreq_path = path(CPU_PREFIX)
        .join(CPUFREQ_PREFIX)
        .join(CPUFREQ_BOOST_SUFFIX);
    if try_exists(&cpufreq_path).await? {
        return Ok((cpufreq_path, CpuBoostDriver::CpuFreq));
    }

    // Try intel_pstate path next
    let intel_pstate_path = path(CPU_PREFIX)
        .join(INTEL_PSTATE_PREFIX)
        .join(INTEL_PSTATE_NO_TURBO_SUFFIX);
    if try_exists(&intel_pstate_path).await? {
        return Ok((intel_pstate_path, CpuBoostDriver::IntelPstate));
    }

    bail!("Could not find CPU boost sysfs path");
}

pub(crate) async fn get_cpu_boost_state() -> Result<CPUBoostState> {
    let (path, driver) = find_cpu_boost_driver().await?;
    let contents = fs::read_to_string(&path)
        .await
        .map_err(|message| anyhow!("Error opening CPU boost sysfs file for reading: {message}"))?;
    match driver {
        CpuBoostDriver::CpuFreq => match contents.trim() {
            // cpufreq's boost property is standard
            // 1 means boost is enabled, 0 means boost is disabled
            "1" => Ok(CPUBoostState::Enabled),
            "0" => Ok(CPUBoostState::Disabled),
            _ => Err(anyhow!("Invalid cpufreq boost state: {contents}")),
        },
        CpuBoostDriver::IntelPstate => match contents.trim() {
            // intel_pstate's no_turbo property is inverted
            // 0 means boost is enabled, 1 means boost is disabled
            "0" => Ok(CPUBoostState::Enabled),
            "1" => Ok(CPUBoostState::Disabled),
            _ => Err(anyhow!("Invalid intel_pstate boost state: {contents}")),
        },
    }
}

pub(crate) async fn set_cpu_boost_state(state: CPUBoostState) -> Result<()> {
    let (path, driver) = find_cpu_boost_driver().await?;
    let contents = match (driver, state) {
        (CpuBoostDriver::CpuFreq, CPUBoostState::Enabled) => "1",
        (CpuBoostDriver::CpuFreq, CPUBoostState::Disabled) => "0",
        (CpuBoostDriver::IntelPstate, CPUBoostState::Enabled) => "0",
        (CpuBoostDriver::IntelPstate, CPUBoostState::Disabled) => "1",
    };
    Ok(write_synced(path, contents.as_bytes())
        .await
        .inspect_err(|message| error!("Error writing to CPU boost sysfs file: {message}"))?)
}

pub(crate) async fn find_hwmon(hwmon: &str) -> Result<PathBuf> {
    find_sysdir(path(HWMON_PREFIX), hwmon).await
}

#[async_trait]
impl TdpLimitManager for AmdgpuHwmonTdpLimitManager {
    async fn get_tdp_limit(&self) -> Result<u32> {
        ensure!(self.is_active().await?, "TDP limiting not active");
        let base = find_hwmon(AMDGPU_HWMON_NAME).await?;
        let power1cap = fs::read_to_string(base.join(TDP_LIMIT1)).await?;
        let power1cap: u32 = power1cap.trim_end().parse()?;
        Ok(power1cap / 1_000_000)
    }

    async fn set_tdp_limit(&self, limit: u32) -> Result<()> {
        ensure!(self.is_active().await?, "TDP limiting not active");
        ensure!(
            self.get_tdp_limit_range().await?.contains(&limit),
            "Invalid limit"
        );

        let data = format!("{limit}000000");

        let base = find_hwmon(AMDGPU_HWMON_NAME).await?;
        write_synced(base.join(TDP_LIMIT1), data.as_bytes())
            .await
            .inspect_err(|message| {
                error!("Error opening sysfs power1_cap file for writing TDP limits {message}");
            })?;

        if let Ok(mut power2file) = File::create(base.join(TDP_LIMIT2)).await {
            power2file
                .write(data.as_bytes())
                .await
                .inspect_err(|message| error!("Error writing to power2_cap file: {message}"))?;
            power2file.flush().await?;
        }
        Ok(())
    }

    async fn get_tdp_limit_range(&self) -> Result<RangeInclusive<u32>> {
        let config = device_config().await?;
        let config = config
            .as_ref()
            .and_then(|config| config.tdp_limit.as_ref())
            .ok_or(anyhow!("No TDP limit configured"))?;

        if let Some(range) = config.range {
            return Ok(range.min..=range.max);
        }
        bail!("No TDP limit range configured");
    }

    async fn is_active(&self) -> Result<bool> {
        let Some(ref performance_profile) = self.performance_profile else {
            return Ok(true);
        };
        if let Some(driver) = &self.platform_profile_driver {
            Ok(driver.lock().await.get_platform_profile().await? == *performance_profile)
        } else {
            Ok(true)
        }
    }
}

impl FirmwareAttributeLimitManager {
    const PREFIX: &str = "/sys/class/firmware-attributes";
    const SPL_SUFFIX: &str = "ppt_pl1_spl";
    const SPPT_SUFFIX: &str = "ppt_pl2_sppt";
    const FPPT_SUFFIX: &str = "ppt_pl3_fppt";
}

#[async_trait]
impl TdpLimitManager for FirmwareAttributeLimitManager {
    async fn get_tdp_limit(&self) -> Result<u32> {
        ensure!(self.is_active().await?, "TDP limiting not active");
        let base = path(Self::PREFIX).join(&self.attribute).join("attributes");

        fs::read_to_string(base.join(Self::SPL_SUFFIX).join("current_value"))
            .await
            .map_err(|message| anyhow!("Error reading sysfs: {message}"))?
            .trim()
            .parse()
            .map_err(|e| anyhow!("Error parsing value: {e}"))
    }

    async fn set_tdp_limit(&self, limit: u32) -> Result<()> {
        ensure!(self.is_active().await?, "TDP limiting not active");
        ensure!(
            self.get_tdp_limit_range().await?.contains(&limit),
            "Invalid limit"
        );

        let base = path(Self::PREFIX).join(&self.attribute).join("attributes");

        let sppt_min = fs::read_to_string(base.join(Self::SPPT_SUFFIX).join("min_value"))
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let fppt_min = fs::read_to_string(base.join(Self::FPPT_SUFFIX).join("min_value"))
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);

        let sppt_max = fs::read_to_string(base.join(Self::SPPT_SUFFIX).join("max_value"))
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        let fppt_max = fs::read_to_string(base.join(Self::FPPT_SUFFIX).join("max_value"))
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(u32::MAX);

        let spl_value = limit;
        let sppt_value = (limit + 1).clamp(sppt_min, sppt_max);
        let fppt_value = (limit + 2).clamp(fppt_min, fppt_max);

        write_synced(
            base.join(Self::SPL_SUFFIX).join("current_value"),
            spl_value.to_string().as_bytes(),
        )
        .await
        .inspect_err(|message| error!("Error writing to sysfs file: {message}"))?;
        write_synced(
            base.join(Self::SPPT_SUFFIX).join("current_value"),
            sppt_value.to_string().as_bytes(),
        )
        .await
        .inspect_err(|message| error!("Error writing to sysfs file: {message}"))?;

        // Only write to FPPT if the path exists
        let fppt_path = base.join(Self::FPPT_SUFFIX).join("current_value");
        if try_exists(&fppt_path).await.unwrap_or(false) {
            write_synced(fppt_path, fppt_value.to_string().as_bytes())
                .await
                .inspect_err(|message| error!("Error writing to sysfs file: {message}"))?;
        }

        Ok(())
    }

    async fn get_tdp_limit_range(&self) -> Result<RangeInclusive<u32>> {
        let base = path(Self::PREFIX)
            .join(&self.attribute)
            .join("attributes")
            .join(Self::SPL_SUFFIX);

        let min: u32 = fs::read_to_string(base.join("min_value"))
            .await
            .map_err(|message| anyhow!("Error reading sysfs: {message}"))?
            .trim()
            .parse()
            .map_err(|e| anyhow!("Error parsing value: {e}"))?;
        let max: u32 = fs::read_to_string(base.join("max_value"))
            .await
            .map_err(|message| anyhow!("Error reading sysfs: {message}"))?
            .trim()
            .parse()
            .map_err(|e| anyhow!("Error parsing value: {e}"))?;
        Ok(min..=max)
    }

    async fn is_active(&self) -> Result<bool> {
        let Some(ref performance_profile) = self.performance_profile else {
            return Ok(true);
        };
        if let Some(driver) = &self.platform_profile_driver {
            Ok(driver.lock().await.get_platform_profile().await? == *performance_profile)
        } else {
            Ok(true)
        }
    }
}

#[async_trait]
impl<'proxy> TdpLimitManager for RemoteInterfaceLimitManager<'proxy> {
    async fn get_tdp_limit(&self) -> Result<u32> {
        let proxy = self
            .proxy
            .as_ref()
            .ok_or(anyhow!("No remote TDP manager"))?;
        Ok(proxy.tdp_limit().await?)
    }

    async fn set_tdp_limit(&self, limit: u32) -> Result<()> {
        let proxy = self
            .proxy
            .as_ref()
            .ok_or(anyhow!("No remote TDP manager"))?;
        Ok(proxy.set_tdp_limit(limit).await?)
    }

    async fn get_tdp_limit_range(&self) -> Result<RangeInclusive<u32>> {
        let proxy = self
            .proxy
            .as_ref()
            .ok_or(anyhow!("No remote TDP manager"))?;
        let min = proxy.tdp_limit_min().await?;
        let max = proxy.tdp_limit_max().await?;
        Ok(min..=max)
    }

    async fn is_active(&self) -> Result<bool> {
        Ok(self.proxy.is_some())
    }

    fn needs_root(&self) -> bool {
        false
    }

    async fn set_proxy(&mut self, proxy: Option<(OwnedBusName, OwnedObjectPath)>) -> Result<()> {
        self.proxy = if let Some((destination, path)) = proxy {
            Some(
                TdpLimit1Proxy::builder(&self.connection)
                    .path(path)
                    .destination(destination)
                    .build()
                    .await?,
            )
        } else {
            None
        };
        Ok(())
    }
}

impl PowerStationTdpLimitManager {
    // PowerStation DBus service information
    const DBUS_SERVICE_NAME: &str = "org.shadowblip.PowerStation";
    const DBUS_BASE_PATH: &str = "/org/shadowblip/Performance/GPU";
    const DBUS_CARD_PREFIX: &str = "card";
    const DBUS_GPU_INTERFACE: &str = "org.shadowblip.GPU";
    const DBUS_GPU_CARD_INTERFACE: &str = "org.shadowblip.GPU.Card";
    const DBUS_TDP_INTERFACE: &str = "org.shadowblip.GPU.Card.TDP";
    const DBUS_INTERFACE_PROPERTIES: &str = "org.freedesktop.DBus.Properties";

    // Find appropriate GPU card path from PowerStation DBus service
    // Uses cached path if available, otherwise performs lookup
    async fn find_gpu_card_path(&self) -> Result<String> {
        // Check if we have a cached path
        if let Some(path) = self.gpu_card_path.lock().unwrap().clone() {
            return Ok(path);
        }

        // Connect to the system DBus
        let connection = Connection::system().await?;

        // Check if PowerStation service is available
        if !self.check_dbus_service(&connection).await? {
            bail!("PowerStation DBus service is not running");
        }

        // Query available GPU cards
        let cards = self.query_gpu_cards(&connection).await?;
        if cards.is_empty() {
            bail!("No GPU cards found in PowerStation");
        }

        // Select the appropriate card (prefer discrete GPU if available)
        let path = self.select_appropriate_card(&connection, cards).await?;

        // Cache the path for future use
        *self.gpu_card_path.lock().unwrap() = Some(path.clone());

        Ok(path)
    }

    // Check if PowerStation DBus service is running
    async fn check_dbus_service(&self, connection: &zbus::Connection) -> Result<bool> {
        use zbus::fdo;
        let proxy = fdo::DBusProxy::new(&connection).await?;
        let names = proxy.list_names().await?;
        Ok(names
            .iter()
            .any(|name| name.as_str() == Self::DBUS_SERVICE_NAME))
    }

    async fn is_performance_profile_active(&self) -> Result<bool> {
        let Some(performance_profile) = self.performance_profile.as_ref() else {
            return Ok(true);
        };
        if let Some(platform_profile_name) = self.platform_profile_name.as_ref() {
            return Ok(
                AcpiPlatformProfileDriver::new(platform_profile_name)
                    .await?
                    .get_platform_profile()
                    .await? == *performance_profile
            );
        }
        let config = device_config().await?;
        let Some(_config) = config
            .as_ref()
            .and_then(|config| config.performance_profile.as_ref())
        else {
            return Ok(true);
        };
        Ok(platform_profile_driver().await?.lock().await.get_platform_profile().await? == *performance_profile)
    }

    // Query all available GPU cards from PowerStation
    async fn query_gpu_cards(&self, connection: &zbus::Connection) -> Result<Vec<String>> {
        let gpu_path = format!("{}", Self::DBUS_BASE_PATH);

        // Get a proxy to the GPU interface
        let path = ObjectPath::try_from(gpu_path.as_str())?;
        let proxy = zbus::Proxy::new(
            connection,
            Self::DBUS_SERVICE_NAME,
            path,
            Self::DBUS_GPU_INTERFACE,
        )
        .await?;

        // Call EnumerateCards method to get all GPU cards
        let cards: Vec<OwnedObjectPath> = proxy
            .call::<_, _, Vec<OwnedObjectPath>>("EnumerateCards", &())
            .await
            .inspect_err(|message| error!("Error calling EnumerateCards: {message}"))?;

        // Extract card names from paths
        let cards: Vec<String> = cards
            .into_iter()
            .filter_map(|path| {
                let path_str = path.to_string();
                path_str
                    .split('/')
                    .last()
                    .filter(|s| s.starts_with(Self::DBUS_CARD_PREFIX))
                    .map(String::from)
            })
            .collect();

        Ok(cards)
    }

    // Select the appropriate GPU card, preferring discrete GPU over integrated
    async fn select_appropriate_card(
        &self,
        connection: &zbus::Connection,
        cards: Vec<String>,
    ) -> Result<String> {
        for card in &cards {
            let card_path = format!("{}/{}", Self::DBUS_BASE_PATH, card);

            // Get a proxy to the Properties interface
            let path = ObjectPath::try_from(card_path.as_str())?;
            let proxy = zbus::Proxy::new(
                connection,
                Self::DBUS_SERVICE_NAME,
                path,
                Self::DBUS_INTERFACE_PROPERTIES,
            )
            .await?;

            // Get the Class property
            let class = proxy
                .call::<_, _, OwnedValue>("Get", &(Self::DBUS_GPU_CARD_INTERFACE, "Class"))
                .await
                .inspect_err(|message| error!("Error calling Get: {message}"))?;

            let class: String = class.try_into()?;

            // If we find a discrete GPU, use it
            if class == "dedicated" {
                return Ok(card_path);
            }
        }

        // If no discrete GPU found, use the first card
        if let Some(card) = cards.first() {
            return Ok(format!("{}/{}", Self::DBUS_BASE_PATH, card));
        }

        bail!("No suitable GPU card found")
    }

    // Set the TDP boost property
    // Helper method to set any TDP-related property on PowerStation
    async fn set_tdp_property(
        &self,
        interface: &str,
        property_name: &str,
        value: u32,
    ) -> Result<()> {
        debug!("Setting PowerStation TDP property {property_name} to {value}");

        // Connect to system DBus
        let connection = Connection::system().await?;

        // Find the GPU card path
        let card_path = self.find_gpu_card_path().await?;

        // Get a proxy to set the property
        let path = ObjectPath::try_from(card_path.as_str())?;
        let proxy = zbus::Proxy::new(
            &connection,
            Self::DBUS_SERVICE_NAME,
            path,
            Self::DBUS_INTERFACE_PROPERTIES,
        )
        .await
        .inspect_err(|message| error!("Error creating proxy: {message}"))?;

        // Set the property (convert u32 to double)
        proxy
            .call::<_, _, ()>(
                "Set",
                &(
                    interface,
                    property_name,
                    zbus::zvariant::Value::from(value as f64),
                ),
            )
            .await
            .inspect_err(|message| error!("Error calling Set: {message}"))?;

        Ok(())
    }

    async fn set_power_profile(&self, profile: &str) -> Result<()> {
        let connection = Connection::system().await?;
        let card_path = self.find_gpu_card_path().await?;
        let path = ObjectPath::try_from(card_path.as_str())?;
        let proxy = zbus::Proxy::new(
            &connection,
            Self::DBUS_SERVICE_NAME,
            path,
            Self::DBUS_INTERFACE_PROPERTIES,
        )
        .await?;
        proxy
            .call::<_, _, ()>(
                "Set",
                &(
                    Self::DBUS_TDP_INTERFACE,
                    "PowerProfile",
                    zbus::zvariant::Value::from(profile),
                ),
            )
            .await?;
        Ok(())
    }

    async fn get_power_station_property(&self, property_name: &str) -> Result<OwnedValue> {
        let connection = Connection::system().await?;
        let card_path = self.find_gpu_card_path().await?;
        let path = ObjectPath::try_from(card_path.as_str())?;
        let proxy = zbus::Proxy::new(
            &connection,
            Self::DBUS_SERVICE_NAME,
            path,
            Self::DBUS_INTERFACE_PROPERTIES,
        )
        .await?;
        Ok(proxy
            .call::<_, _, OwnedValue>(
                "Get",
                &(Self::DBUS_TDP_INTERFACE, property_name),
            )
            .await?)
    }

    // Helper method to get property values from D-Bus
    async fn get_tdp_property(&self, property_name: &str, interface: &str) -> Result<f64> {
        // Connect to system DBus
        let connection = Connection::system().await?;

        // Find the GPU card path
        let card_path = self
            .find_gpu_card_path()
            .await
            .inspect_err(|message| error!("Error finding GPU card path: {message}"))?;

        // Get a proxy to query property
        let path = ObjectPath::try_from(card_path.as_str())?;
        let proxy = zbus::Proxy::new(
            &connection,
            Self::DBUS_SERVICE_NAME,
            path,
            Self::DBUS_INTERFACE_PROPERTIES,
        )
        .await
        .inspect_err(|message| error!("Error creating proxy: {message}"))?;

        // Get the property
        let value = proxy
            .call::<_, _, OwnedValue>("Get", &(interface, property_name))
            .await
            .inspect_err(|message| error!("Error calling Get for {property_name}: {message}"))?;

        // Convert to f64
        let value: f64 = value.try_into()?;
        Ok(value)
    }

    async fn get_min_tdp(&self) -> Result<u32> {
        let min_tdp = self
            .get_tdp_property("MinTdp", Self::DBUS_TDP_INTERFACE)
            .await?;
        Ok(min_tdp.round() as u32)
    }

    async fn get_max_tdp(&self) -> Result<u32> {
        let max_tdp = self
            .get_tdp_property("MaxTdp", Self::DBUS_TDP_INTERFACE)
            .await?;
        Ok(max_tdp.round() as u32)
    }

    async fn get_max_boost(&self) -> Result<u32> {
        let max_boost = self
            .get_tdp_property("MaxBoost", Self::DBUS_TDP_INTERFACE)
            .await?;
        Ok(max_boost.round() as u32)
    }

    async fn set_tdp_boost(&self, boost: u32) -> Result<()> {
        self.set_tdp_property(Self::DBUS_TDP_INTERFACE, "Boost", boost)
            .await
    }
}

#[async_trait]
impl TdpLimitManager for PowerStationTdpLimitManager {
    async fn get_tdp_limit(&self) -> Result<u32> {
        debug!("Getting PowerStation TDP limit");
        let tdp_value = self
            .get_tdp_property("TDP", Self::DBUS_TDP_INTERFACE)
            .await?;
        Ok(tdp_value.round() as u32)
    }

    async fn set_tdp_limit(&self, limit: u32) -> Result<()> {
        debug!("Setting PowerStation TDP limit to {limit}");
        // Check if limit is within range
        let range = self.get_tdp_limit_range().await?;
        ensure!(
            range.contains(&limit),
            "TDP limit {} is outside allowed range {:?}",
            limit,
            range
        );
        let max_boost = self.get_max_boost().await?;

        // Use the common method to set the TDP property
        self.set_tdp_property(Self::DBUS_TDP_INTERFACE, "TDP", limit)
            .await?;
        self.set_tdp_boost(max_boost).await?;
        Ok(())
    }

    // Implementation of the required get_tdp_limit_range method
    async fn get_tdp_limit_range(&self) -> Result<RangeInclusive<u32>> {
        let min_tdp = self
            .get_min_tdp()
            .await
            .map_err(|e| anyhow!("Error getting min TDP: {e}"))?;
        let max_tdp = self
            .get_max_tdp()
            .await
            .map_err(|e| anyhow!("Error getting max TDP: {e}"))?;
        Ok(min_tdp..=max_tdp)
    }

    async fn is_active(&self) -> Result<bool> {
        let connection = Connection::system().await?;
        Ok(self.check_dbus_service(&connection).await?
            && self.is_performance_profile_active().await?)
    }
}

async fn battery_charge_limit_method() -> Result<BatteryChargeLimitMethod> {
    let config = device_config().await?;
    let config = config
        .as_ref()
        .and_then(|config| config.battery_charge_limit.as_ref())
        .ok_or(anyhow!("No battery charge limit configured"))?;
    Ok(config.method.clone())
}

async fn find_battery_attribute(attribute: &str) -> Result<Option<PathBuf>> {
    for base in SB_PATHS {
        let mut dir = match read_dir(path(base)).await {
            Ok(dir) => dir,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        while let Some(entry) = dir.next_entry().await? {
            let path = entry.path();
            let path = match read_to_string(path.join("type")).await {
                Ok(s) if s.trim() == "Battery" => path.join(attribute),
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => continue,
            };
            if try_exists(&path).await? {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

async fn find_battery_charge_path() -> Result<PathBuf> {
    match battery_charge_limit_method().await? {
        BatteryChargeLimitMethod::AcpiSb => {
            if let Some(path) = find_battery_attribute(SB_LIMIT_PATH).await? {
                return Ok(path);
            }
        }
        BatteryChargeLimitMethod::ChargeTypes { .. } => {
            if let Some(path) = find_battery_attribute(SB_CHARGE_TYPES_PATH).await? {
                return Ok(path);
            }
        }
        BatteryChargeLimitMethod::HwmonAttribute { hwmon, attribute } => {
            let base = find_hwmon(hwmon.as_str()).await?;
            let path = base.join(attribute);
            if try_exists(&path).await? {
                return Ok(path);
            }
        }
    }
    bail!("Battery not found");
}

fn parse_max_charge_level(result: std::io::Result<String>) -> Result<i32> {
    match result {
        Ok(s) => s
            .trim()
            .parse()
            .map_err(|e| anyhow!("Error parsing value: {e}")),
        // asus-wmi may return ENODATA until userspace writes a value
        Err(e) if e.raw_os_error().map(Errno::from_raw) == Some(Errno::ENODATA) => Ok(-1),
        Err(e) => Err(anyhow!("Error reading sysfs: {e}")),
    }
}

fn selected_charge_type(contents: &str) -> Result<&str> {
    contents
        .split_whitespace()
        .find_map(|charge_type| charge_type.strip_prefix('[')?.strip_suffix(']'))
        .ok_or(anyhow!("No charge type selected"))
}

/// Returns `long_life_limit` when `Long_Life` is selected and 0 (no limit)
/// for any other charge type
fn parse_charge_types_level(contents: &str, long_life_limit: i32) -> Result<i32> {
    if selected_charge_type(contents)? == CHARGE_TYPE_LONG_LIFE {
        Ok(long_life_limit)
    } else {
        Ok(0)
    }
}

pub(crate) async fn get_max_charge_level() -> Result<i32> {
    let path = find_battery_charge_path().await?;
    let contents = read_to_string(path).await;
    if let BatteryChargeLimitMethod::ChargeTypes { long_life_limit } =
        battery_charge_limit_method().await?
    {
        let contents = contents.map_err(|e| anyhow!("Error reading sysfs: {e}"))?;
        return parse_charge_types_level(&contents, long_life_limit);
    }
    parse_max_charge_level(contents)
}

pub(crate) async fn set_max_charge_level(limit: i32) -> Result<oneshot::Receiver<SysfsWritten>> {
    ensure!((0..=100).contains(&limit), "Invalid limit");
    let path = find_battery_charge_path().await?;
    ensure!(
        charge_types_long_life_limit().await.is_none(),
        "charge_types limits are applied by ChargeTypesLimitService"
    );
    sysfs_queued_write(path, limit.to_string().into_bytes()).await
}

/// Returns the firmware `Long_Life` limit if the battery charge limit uses
/// `charge_types`
pub(crate) async fn charge_types_long_life_limit() -> Option<i32> {
    match battery_charge_limit_method().await {
        Ok(BatteryChargeLimitMethod::ChargeTypes { long_life_limit }) => Some(long_life_limit),
        _ => None,
    }
}

/// Checks a limit for `ChargeTypesLimitService` before it is stored
pub(crate) async fn check_charge_types_limit(limit: i32) -> Result<()> {
    ensure!((0..=100).contains(&limit), "Invalid limit");
    find_battery_charge_path().await.map(|_| ())
}

async fn battery_capacity() -> Result<i32> {
    let path = find_battery_attribute("capacity")
        .await?
        .ok_or(anyhow!("Battery not found"))?;
    Ok(read_to_string(path).await?.trim().parse()?)
}

/// `Long_Life` stops charging at `long_life_limit` and holds any higher level,
/// so a higher limit is reached by charging in `Standard` until the battery
/// gets there. 0 and 100 mean no limit.
fn charge_type_for_limit(limit: i32, long_life_limit: i32, capacity: i32) -> &'static str {
    if limit <= 0 || limit >= 100 || (limit > long_life_limit && capacity < limit) {
        CHARGE_TYPE_STANDARD
    } else {
        CHARGE_TYPE_LONG_LIFE
    }
}

/// Applies the battery charge limit for the `charge_types` method. Limits
/// above the firmware limit are followed by polling the battery level, and
/// `Long_Life` is selected before sleep and shutdown so the battery never
/// charges past the limit while nothing is watching.
pub(crate) struct ChargeTypesLimitService {
    /// Requested limit, `None` until one is requested; the firmware setting is
    /// left alone until then
    limit: watch::Receiver<Option<i32>>,
    long_life_limit: i32,
}

impl ChargeTypesLimitService {
    pub(crate) async fn init(
        limit: watch::Receiver<Option<i32>>,
    ) -> Option<ChargeTypesLimitService> {
        let long_life_limit = charge_types_long_life_limit().await?;
        Some(ChargeTypesLimitService {
            limit,
            long_life_limit,
        })
    }

    /// Whether the limit is above the firmware limit and needs polling
    fn polling(&self) -> bool {
        matches!(*self.limit.borrow(), Some(limit) if limit > self.long_life_limit && limit < 100)
    }

    async fn select(&self, charge_type: &str) -> Result<()> {
        let path = find_battery_charge_path().await?;
        if selected_charge_type(&read_to_string(&path).await?)? != charge_type {
            info!("Selecting {charge_type} battery charge type");
            write_synced(path, charge_type.as_bytes()).await?;
        }
        Ok(())
    }

    async fn update(&self) -> Result<()> {
        let Some(limit) = *self.limit.borrow() else {
            return Ok(());
        };
        let capacity = if self.polling() {
            battery_capacity().await?
        } else {
            0
        };
        self.select(charge_type_for_limit(limit, self.long_life_limit, capacity))
            .await
    }

    async fn apply(&self) {
        if let Err(e) = self.update().await {
            warn!("Failed to apply battery charge limit: {e}");
        }
    }

    async fn prepare_for_sleep(&self) {
        if self.polling()
            && let Err(e) = self.select(CHARGE_TYPE_LONG_LIFE).await
        {
            warn!("Failed to hold battery charge before sleep: {e}");
        }
    }
}

async fn inhibit_sleep(login1: Option<&Login1ManagerProxy<'_>>) -> Option<zbus::OwnedFd> {
    login1?
        .inhibit("sleep", "SteamOS Manager", "Battery charge limit", "delay")
        .await
        .inspect_err(|e| warn!("Failed to take sleep inhibitor: {e}"))
        .ok()
}

async fn next_prepare_for_sleep(
    signals: Option<&mut PrepareForSleepStream>,
) -> Option<PrepareForSleep> {
    match signals {
        Some(signals) => signals.next().await,
        None => std::future::pending().await,
    }
}

impl Service for ChargeTypesLimitService {
    const NAME: &'static str = "charge-types-limit";

    async fn run(&mut self) -> Result<()> {
        let login1 = match system_connection().await {
            Ok(connection) => Login1ManagerProxy::new(&connection)
                .await
                .inspect_err(|e| warn!("Failed to connect to logind: {e}"))
                .ok(),
            Err(e) => {
                warn!("Failed to connect to system bus: {e}");
                None
            }
        };
        let mut sleep_signals = match login1.as_ref() {
            Some(login1) => login1
                .receive_prepare_for_sleep()
                .await
                .inspect_err(|e| warn!("Failed to watch for sleep: {e}"))
                .ok(),
            None => None,
        };
        let mut sleep_inhibitor = inhibit_sleep(login1.as_ref()).await;
        let mut poll = interval(CHARGE_TYPES_POLL_INTERVAL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        poll.reset();

        self.apply().await;
        loop {
            tokio::select! {
                _ = poll.tick() => {
                    if !self.polling() {
                        continue;
                    }
                },
                res = self.limit.changed() => {
                    if res.is_err() {
                        return Ok(());
                    }
                },
                Some(signal) = next_prepare_for_sleep(sleep_signals.as_mut()) => {
                    match signal.args() {
                        Ok(args) if args.start => {
                            self.prepare_for_sleep().await;
                            drop(sleep_inhibitor.take());
                            continue;
                        }
                        Ok(_) => sleep_inhibitor = inhibit_sleep(login1.as_ref()).await,
                        Err(e) => warn!("Failed to read PrepareForSleep: {e}"),
                    }
                },
            }
            self.apply().await;
        }
    }

    async fn shutdown(&mut self) -> Result<()> {
        if self.polling() {
            self.select(CHARGE_TYPE_LONG_LIFE).await?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct AcpiPlatformProfileDriver {
    path: PathBuf,
}

#[derive(Debug)]
pub(crate) struct CustomPlatformProfileDriver {
    profiles: HashMap<String, CustomPerformanceProfile>,
    current_profile: Option<String>,
    proxy: Option<RootManagerProxy<'static>>,
    gpu_performance_level_driver: Option<ArcMutexBox<dyn GpuPerformanceLevelDriver>>,
    saved_gpu_performance_level: Option<GpuPerformanceLevel>,
}

#[async_trait]
pub(crate) trait PlatformProfileDriver: Send + Sync + Debug {
    // This can be used from the user and root managers
    async fn get_available_platform_profiles(&self) -> Result<Vec<String>>;
    // This can be used from the user and root managers
    async fn get_platform_profile(&self) -> Result<String>;
    // This can only be used from the root manager
    async fn set_platform_profile(&mut self, profile: &str) -> Result<()>;
}

impl AcpiPlatformProfileDriver {
    async fn new(name: &str) -> Result<Self> {
        let path = find_sysdir(path(PLATFORM_PROFILE_PREFIX), name).await?;
        Ok(Self { path })
    }
}

#[async_trait]
impl PlatformProfileDriver for AcpiPlatformProfileDriver {
    async fn get_available_platform_profiles(&self) -> Result<Vec<String>> {
        Ok(fs::read_to_string(self.path.join("choices"))
            .await
            .map_err(|message| anyhow!("Error reading sysfs: {message}"))?
            .trim()
            .split(' ')
            .map(ToString::to_string)
            .collect())
    }

    async fn get_platform_profile(&self) -> Result<String> {
        Ok(fs::read_to_string(self.path.join("profile"))
            .await
            .map_err(|message| anyhow!("Error reading sysfs: {message}"))?
            .trim()
            .to_string())
    }

    async fn set_platform_profile(&mut self, profile: &str) -> Result<()> {
        fs::write(self.path.join("profile"), profile.as_bytes())
            .await
            .map_err(|message| anyhow!("Error writing to sysfs: {message}"))
    }
}

impl CustomPlatformProfileDriver {
    async fn new(
        profiles: &HashMap<String, CustomPerformanceProfile>,
        current_profile: Option<String>,
    ) -> Result<Self> {
        let proxy = if !is_root() {
            let connection = system_connection().await?;
            Some(
                RootManagerProxy::builder(&connection)
                    .cache_properties(CacheProperties::No)
                    .build()
                    .await?,
            )
        } else {
            None
        };
        let mut driver = CustomPlatformProfileDriver {
            profiles: profiles.clone(),
            current_profile,
            proxy,
            gpu_performance_level_driver: gpu_performance_level_driver().await.ok(),
            saved_gpu_performance_level: None,
        };
        driver.setup().await?;
        Ok(driver)
    }

    async fn setup(&mut self) -> Result<()> {
        if !is_root() {
            return Ok(());
        }
        let Some(profile) = self.current_profile.take() else {
            return Ok(());
        };
        self.set_platform_profile(&profile).await
    }
}

#[async_trait]
impl PlatformProfileDriver for CustomPlatformProfileDriver {
    async fn get_available_platform_profiles(&self) -> Result<Vec<String>> {
        Ok(self.profiles.keys().cloned().collect())
    }

    async fn get_platform_profile(&self) -> Result<String> {
        Ok(if let Some(proxy) = self.proxy.as_ref() {
            proxy.performance_profile().await?
        } else {
            self.current_profile
                .clone()
                .ok_or(anyhow!("No profile is currently set"))?
        })
    }

    async fn set_platform_profile(&mut self, profile: &str) -> Result<()> {
        let Some(profile_info) = self.profiles.get(profile) else {
            bail!("Unknown custom profile '{profile}'");
        };
        for cpufreq in &profile_info.cpufreq {
            cpufreq.write_sysfs_contents().await?;
        }
        if let Some(driver) = &self.gpu_performance_level_driver {
            let mut driver = driver.lock().await;
            if let Some(new_level) = profile_info.gpu_performance_level.as_ref() {
                let new_level = driver.performance_level_from_str(new_level)?;
                if self.saved_gpu_performance_level.is_none() {
                    self.saved_gpu_performance_level = Some(driver.get_performance_level().await?);
                }
                driver.set_performance_level(new_level).await?;
            } else if let Some(old_level) = self.saved_gpu_performance_level {
                driver.set_performance_level(old_level).await?;
                self.saved_gpu_performance_level = None;
            }
        }
        self.current_profile = Some(profile.to_string());
        Ok(())
    }
}

fn power_station_profile_manager() -> PowerStationTdpLimitManager {
    PowerStationTdpLimitManager {
        gpu_card_path: StdMutex::new(None),
        platform_profile_name: None,
        performance_profile: None,
    }
}

#[async_trait]
impl PlatformProfileDriver for PowerStationTdpLimitManager {
    async fn get_available_platform_profiles(&self) -> Result<Vec<String>> {
        self
            .get_power_station_property("PowerProfilesAvailable")
            .await?
            .try_into()
            .map_err(Into::into)
    }

    async fn get_platform_profile(&self) -> Result<String> {
        self
            .get_power_station_property("PowerProfile")
            .await?
            .try_into()
            .map_err(Into::into)
    }

    async fn set_platform_profile(&mut self, profile: &str) -> Result<()> {
        self.set_power_profile(profile).await
    }
}

pub(crate) async fn register_tdp_limit1(
    ctx: &mut Option<UnboundedSender<TdpManagerCommand>>,
    proxy: TdpLimit1Proxy<'_>,
    object_server: &ObjectServer,
) -> fdo::Result<()> {
    let Some(sender) = ctx else {
        return Ok(());
    };

    let proxy = proxy.inner();
    let destination = proxy.destination().clone().into();
    let path = proxy.path().clone().into();
    let (tx, rx) = oneshot::channel();
    sender
        .send(TdpManagerCommand::SetProxy(Some((destination, path)), tx))
        .map_err(|_| fdo::Error::Failed(String::from("TDP manager exited prematurely")))?;
    rx.await
        .map_err(to_zbus_fdo_error)?
        .map_err(to_zbus_fdo_error)?;

    let tdp_limit = TdpLimit1 {
        manager: sender.clone(),
        order: SerialOrderValidator::default(),
    };
    object_server.at(MANAGER_PATH, tdp_limit).await?;
    Ok(())
}

pub(crate) async fn unregister_tdp_limit1(
    ctx: Option<&mut Option<UnboundedSender<TdpManagerCommand>>>,
    object_server: &ObjectServer,
) -> zbus::Result<()> {
    object_server.remove::<TdpLimit1, _>(MANAGER_PATH).await?;

    let Some(Some(sender)) = ctx else {
        return Ok(());
    };

    let (tx, rx) = oneshot::channel();
    sender
        .send(TdpManagerCommand::SetProxy(None, tx))
        .map_err(|_| zbus::Error::Failure(String::from("TDP manager exited prematurely")))?;
    rx.await.map_err(to_zbus_error)?.map_err(to_zbus_error)
}

impl TdpManagerService {
    pub async fn new(channel: UnboundedReceiver<TdpManagerCommand>) -> Result<TdpManagerService> {
        let config = device_config().await?;
        let download_mode_limit = config
            .as_ref()
            .and_then(|config| config.tdp_limit.as_ref())
            .and_then(|config| config.download_mode_limit);
        let download_mode_fan_speed = config
            .as_ref()
            .and_then(|config| config.fan_speed.as_ref())
            .and_then(|config| config.download_mode_fan_speed);

        let system = system_connection().await?;
        let session = session_connection().await?;
        let manager = tdp_limit_manager().await?;
        let proxy = RootManagerProxy::new(&system).await?;

        Ok(TdpManagerService {
            proxy,
            session,
            channel,
            download_set: JoinSet::new(),
            download_handles: HashMap::new(),
            previous_limit: None,
            download_mode_limit,
            download_mode_fan_speed,
            manager,
            restart_fan_control_service: false,
        })
    }

    async fn update_download_mode(&mut self) -> Result<()> {
        if !self.manager.is_active().await? {
            return Ok(());
        }

        let Some(download_mode_limit) = self.download_mode_limit else {
            return Ok(());
        };

        let Some(current_limit) = NonZeroU32::new(self.manager.get_tdp_limit().await?) else {
            // If current_limit is 0 then the interface is broken, likely because TDP limiting
            // isn't possible with the current power profile or system, so we should just ignore
            // it for now.
            return Ok(());
        };

        if self.download_handles.is_empty() {
            if let Some(previous_limit) = self.previous_limit {
                debug!("Leaving download mode, setting TDP to {previous_limit}");
                self.set_tdp_limit(previous_limit.get()).await?;
                self.previous_limit = None;
            }
            if self.restart_fan_control_service {
                debug!("Leaving download mode, restarting fan control service");
                self.proxy
                    .set_fan_control_state(FanControlState::Os as u32)
                    .await
                    .inspect_err(|e| warn!("Failed to restart fan control service: {e}"))
                    .ok();
                self.restart_fan_control_service = false;
            }
        } else {
            if self.previous_limit.is_none() {
                debug!("Entering download mode, caching TDP limit of {current_limit}");
                self.previous_limit = Some(current_limit);
            }
            if current_limit != download_mode_limit {
                self.set_tdp_limit(download_mode_limit.get()).await?;
            }
            if let Some(fan_rpm) = self.download_mode_fan_speed {
                // Stop fan control service if running before setting a fixed fan speed.
                let state = self
                    .proxy
                    .fan_control_state()
                    .await
                    .inspect_err(|e| warn!("Failed to get fan control state: {e}"))?;

                if state == FanControlState::Os as u32 {
                    debug!("Entering download mode, stopping fan control service");
                    self.proxy
                        .set_fan_control_state(FanControlState::Bios as u32)
                        .await
                        .inspect_err(|e| warn!("Failed to stop fan control service: {e}"))?;
                    self.restart_fan_control_service = true;
                }
                debug!("Setting fan speed to {} RPM", fan_rpm.get());
                self.proxy
                    .set_fan_speed(fan_rpm.get())
                    .await
                    .inspect_err(|e| warn!("Failed to set fan speed: {e}"))?;
            }
        }

        Ok(())
    }

    async fn get_download_mode_handle(
        &mut self,
        identifier: impl AsRef<str>,
    ) -> Result<Option<OwnedFd>> {
        if self.download_mode_limit.is_none() {
            return Ok(None);
        }
        let (send, recv) = pipe::pipe()?;
        let identifier = identifier.as_ref().to_string();
        self.download_handles
            .entry(identifier.clone())
            .and_modify(|count| *count += 1)
            .or_insert(1);
        self.download_set
            .spawn(TdpManagerService::wait_on_handle(recv, identifier));
        self.update_download_mode().await?;
        Ok(Some(send.into_blocking_fd()?))
    }

    async fn wait_on_handle(recv: pipe::Receiver, identifier: String) -> String {
        loop {
            let mut buf = [0; 1024];
            let read = match recv.ready(Interest::READABLE).await {
                Ok(r) if r.is_read_closed() => break,
                Ok(r) if r.is_readable() => recv.try_read(&mut buf),
                Err(e) => Err(e),
                Ok(e) => {
                    warn!("Download mode handle received unexpected event: {e:?}");
                    break;
                }
            };
            if let Err(e) = read {
                warn!("Download mode handle received unexpected error: {e:?}");
                break;
            }
        }
        identifier
    }

    async fn set_tdp_limit(&self, limit: u32) -> Result<()> {
        if self.manager.needs_root() {
            self.proxy
                .set_tdp_limit(limit)
                .await
                .inspect_err(|e| error!("Failed to set TDP limit: {e}"))?;
        } else {
            self.manager.set_tdp_limit(limit).await?;
        }

        let object_server = self.session.object_server().clone();
        tokio::spawn(async move {
            if let Ok(interface) = object_server.interface::<_, TdpLimit1>(MANAGER_PATH).await {
                let ctx = interface.signal_emitter();
                let _ = interface.get().await.tdp_limit_changed(ctx).await;
            }
        });
        Ok(())
    }

    async fn handle_command(&mut self, command: TdpManagerCommand) -> Result<()> {
        match command {
            TdpManagerCommand::SetTdpLimit(limit) => {
                if self.download_handles.is_empty() {
                    self.set_tdp_limit(limit).await?;
                }
            }
            TdpManagerCommand::GetTdpLimit(reply) => {
                let _ = reply.send(self.manager.get_tdp_limit().await);
            }
            TdpManagerCommand::GetTdpLimitRange(reply) => {
                let _ = reply.send(self.manager.get_tdp_limit_range().await);
            }
            TdpManagerCommand::IsActive(reply) => {
                let _ = reply.send(self.manager.is_active().await);
            }
            TdpManagerCommand::UpdateDownloadMode => {
                self.update_download_mode().await?;
            }
            TdpManagerCommand::EnterDownloadMode(identifier, reply) => {
                let fd = self.get_download_mode_handle(identifier).await;
                let _ = reply.send(fd);
            }
            TdpManagerCommand::ListDownloadModeHandles(reply) => {
                let _ = reply.send(self.download_handles.clone());
            }
            TdpManagerCommand::SetProxy(proxy, reply) => {
                let _ = reply.send(self.manager.set_proxy(proxy).await);
            }
        }
        Ok(())
    }
}

impl Service for TdpManagerService {
    const NAME: &'static str = "tdp-manager";

    async fn run(&mut self) -> Result<()> {
        loop {
            if self.download_set.is_empty() {
                let message = match self.channel.recv().await {
                    None => bail!("TDP manager service channel broke"),
                    Some(message) => message,
                };
                let _ = self
                    .handle_command(message)
                    .await
                    .inspect_err(|e| error!("Failed to handle command: {e}"));
            } else {
                tokio::select! {
                    message = self.channel.recv() => {
                        let message = match message {
                            None => bail!("TDP manager service channel broke"),
                            Some(message) => message,
                        };
                        let _ = self.handle_command(message)
                            .await
                            .inspect_err(|e| error!("Failed to handle command: {e}"));
                    },
                    identifier = self.download_set.join_next() => {
                        match identifier {
                            None => (),
                            Some(Ok(identifier)) => {
                                match self.download_handles.entry(identifier) {
                                    Entry::Occupied(e) if e.get() == &1 => {
                                        e.remove();
                                        if self.download_handles.is_empty()
                                            && let Err(e) = self.update_download_mode().await
                                        {
                                            error!("Failed to update download mode: {e}");
                                        }
                                    },
                                    Entry::Occupied(mut e) => *e.get_mut() -= 1,
                                    Entry::Vacant(_) => (),
                                }
                            }
                            Some(Err(e)) => warn!("Failed to get closed download mode handle: {e}"),
                        }
                    },
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use anyhow::anyhow;
    use std::collections::HashSet;
    use std::time::Duration;
    use tokio::fs::{create_dir_all, read_to_string, remove_dir, write};
    use tokio::sync::mpsc::{Sender, channel, unbounded_channel};
    use tokio::time::sleep;
    use zbus::{fdo, interface};

    use crate::gpu::test::setup_devfreq_powersave;
    use crate::gpu::{DevfreqPerformanceLevel, GpuPerformanceLevel};
    use crate::hardware::{
        BatteryChargeLimitConfig, DeviceConfig, FanSpeedConfig, FirmwareAttributeConfig,
        PerformanceProfileConfig, RangeConfig, TdpLimitConfig,
    };
    use crate::testing::Connections;
    use crate::{enum_on_off, enum_roundtrip, testing};

    #[derive(Debug, Default, Clone)]
    pub struct Nodes {
        cpu_boost: bool,
        cpu_scheduler: bool,
        tdp_limit: bool,
    }

    impl Nodes {
        pub fn all() -> Nodes {
            Nodes {
                cpu_boost: true,
                cpu_scheduler: true,
                tdp_limit: true,
            }
        }

        pub fn none() -> Nodes {
            Nodes::default()
        }
    }

    async fn setup() -> Result<()> {
        // Use hwmon5 just as a test. We needed a subfolder of HWMON_PREFIX
        // and this is as good as any.
        let base = path(HWMON_PREFIX).join("hwmon5");
        let filename = base.join("device");
        // Creates hwmon path, including device subpath
        create_dir_all(filename).await?;
        // Writes name file as addgpu so find_hwmon() will find it.
        write_synced(base.join("name"), AMDGPU_HWMON_NAME.as_bytes()).await?;
        Ok(())
    }

    pub async fn create_nodes(which: &Nodes) -> Result<()> {
        setup().await?;
        if which.cpu_boost {
            let base = path(CPU_PREFIX);
            let cpufreq_base = base.join(CPUFREQ_PREFIX);
            create_dir_all(&cpufreq_base).await?;
            write(cpufreq_base.join(CPUFREQ_BOOST_SUFFIX), b"1\n").await?;
        }

        if which.cpu_scheduler {
            let lavd_path = path(LAVD_PATH);
            create_dir_all(lavd_path.parent().unwrap()).await?;
            write(lavd_path, b"").await?;
        }

        let base = find_hwmon(AMDGPU_HWMON_NAME).await?;

        if which.tdp_limit {
            let filename = base.join(TDP_LIMIT1);
            write(filename.as_path(), "15000000\n").await?;
        }

        let base = path(HWMON_PREFIX).join("hwmon6");
        create_dir_all(&base).await?;

        write(base.join("name"), "steamdeck_hwmon\n").await?;

        write(base.join("max_battery_charge_level"), "10\n").await?;

        let base = path(PLATFORM_PROFILE_PREFIX).join("platform-profile0");
        create_dir_all(&base).await?;
        write_synced(base.join("name"), b"power-driver\n").await?;
        write_synced(base.join("choices"), b"a b c\n").await?;

        Ok(())
    }

    #[test]
    fn cpu_governor_roundtrip() {
        enum_roundtrip!(CPUScalingGovernor {
            "conservative": str = Conservative,
            "ondemand": str = OnDemand,
            "userspace": str = UserSpace,
            "powersave": str = PowerSave,
            "performance": str = Performance,
            "schedutil": str = SchedUtil,
        });
        assert!(CPUScalingGovernor::from_str("usersave").is_err());
    }

    #[tokio::test]
    async fn test_gpu_hwmon_get_tdp_limit() {
        let mut handle = testing::start();
        _ = handle.new_dbus().await.expect("new_dbus");

        let config = DeviceConfig {
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::AmdgpuHwmon,
                range: Some(RangeConfig { min: 3, max: 15 }),
                download_mode_limit: None,
                firmware_attribute: None,
                performance_profile: None,
            }),
            ..DeviceConfig::default()
        };
        handle.test.set_device_config(config).await;
        handle
            .populate_connections(Connections::System)
            .await
            .unwrap();
        let manager = tdp_limit_manager().await.unwrap();

        setup().await.expect("setup");
        let hwmon = path(HWMON_PREFIX);

        assert!(manager.get_tdp_limit().await.is_err());

        write(hwmon.join("hwmon5").join(TDP_LIMIT1), "15000000\n")
            .await
            .expect("write");
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);
    }

    #[tokio::test]
    async fn test_gpu_hwmon_set_tdp_limit() {
        let mut handle = testing::start();
        _ = handle.new_dbus().await.expect("new_dbus");

        let config = DeviceConfig {
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::AmdgpuHwmon,
                range: Some(RangeConfig { min: 3, max: 15 }),
                download_mode_limit: None,
                firmware_attribute: None,
                performance_profile: None,
            }),
            ..DeviceConfig::default()
        };
        handle.test.set_device_config(config).await;
        handle
            .populate_connections(Connections::System)
            .await
            .unwrap();
        let manager = tdp_limit_manager().await.unwrap();

        assert_eq!(
            manager.set_tdp_limit(2).await.unwrap_err().to_string(),
            anyhow!("Invalid limit").to_string()
        );
        assert_eq!(
            manager.set_tdp_limit(20).await.unwrap_err().to_string(),
            anyhow!("Invalid limit").to_string()
        );
        assert!(manager.set_tdp_limit(10).await.is_err());

        let hwmon = path(HWMON_PREFIX);
        assert_eq!(
            manager.set_tdp_limit(10).await.unwrap_err().to_string(),
            anyhow!("No such file or directory (os error 2)").to_string()
        );

        setup().await.expect("setup");
        let hwmon = hwmon.join("hwmon5");
        create_dir_all(hwmon.join(TDP_LIMIT1))
            .await
            .expect("create_dir_all");
        create_dir_all(hwmon.join(TDP_LIMIT2))
            .await
            .expect("create_dir_all");
        assert_eq!(
            manager.set_tdp_limit(10).await.unwrap_err().to_string(),
            anyhow!("Is a directory (os error 21)").to_string()
        );

        remove_dir(hwmon.join(TDP_LIMIT1))
            .await
            .expect("remove_dir");
        write(hwmon.join(TDP_LIMIT1), "0").await.expect("write");
        assert!(manager.set_tdp_limit(10).await.is_ok());
        let power1_cap = read_to_string(hwmon.join(TDP_LIMIT1))
            .await
            .expect("power1_cap");
        assert_eq!(power1_cap, "10000000");

        remove_dir(hwmon.join(TDP_LIMIT2))
            .await
            .expect("remove_dir");
        write(hwmon.join(TDP_LIMIT2), "0").await.expect("write");
        assert!(manager.set_tdp_limit(15).await.is_ok());
        let power1_cap = read_to_string(hwmon.join(TDP_LIMIT1))
            .await
            .expect("power1_cap");
        assert_eq!(power1_cap, "15000000");
        let power2_cap = read_to_string(hwmon.join(TDP_LIMIT2))
            .await
            .expect("power2_cap");
        assert_eq!(power2_cap, "15000000");
    }

    #[test]
    fn cpu_boost_state_roundtrip() {
        enum_roundtrip!(CPUBoostState {
            0: u32 = Disabled,
            1: u32 = Enabled,
            "disabled": str = Disabled,
            "enabled": str = Enabled,
        });
        enum_on_off!(CPUBoostState => (Enabled, Disabled));
        assert!(CPUBoostState::try_from(2).is_err());
        assert!(CPUBoostState::from_str("enabld").is_err());
    }

    #[tokio::test]
    async fn read_cpu_available_governors() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX).join(CPU0_NAME);
        create_dir_all(&base).await.expect("create_dir_all");

        let contents = "conservative ondemand userspace powersave performance schedutil";
        write(base.join(CPU_SCALING_AVAILABLE_GOVERNORS_SUFFIX), contents)
            .await
            .expect("write");

        assert_eq!(
            get_available_cpu_scaling_governors().await.unwrap(),
            vec![
                CPUScalingGovernor::Conservative,
                CPUScalingGovernor::OnDemand,
                CPUScalingGovernor::UserSpace,
                CPUScalingGovernor::PowerSave,
                CPUScalingGovernor::Performance,
                CPUScalingGovernor::SchedUtil
            ]
        );
    }

    #[tokio::test]
    async fn read_invalid_cpu_available_governors() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX).join(CPU0_NAME);
        create_dir_all(&base).await.expect("create_dir_all");

        let contents =
            "conservative ondemand userspace rescascade powersave performance schedutil\n";
        write(base.join(CPU_SCALING_AVAILABLE_GOVERNORS_SUFFIX), contents)
            .await
            .expect("write");

        assert_eq!(
            get_available_cpu_scaling_governors().await.unwrap(),
            vec![
                CPUScalingGovernor::Conservative,
                CPUScalingGovernor::OnDemand,
                CPUScalingGovernor::UserSpace,
                CPUScalingGovernor::PowerSave,
                CPUScalingGovernor::Performance,
                CPUScalingGovernor::SchedUtil
            ]
        );
    }

    #[tokio::test]
    async fn read_cpu_governor() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX).join(CPU0_NAME);
        create_dir_all(&base).await.expect("create_dir_all");

        let contents = "ondemand\n";
        write(base.join(CPU_SCALING_GOVERNOR_SUFFIX), contents)
            .await
            .expect("write");

        assert_eq!(
            get_cpu_scaling_governor().await.unwrap(),
            CPUScalingGovernor::OnDemand
        );
    }

    #[tokio::test]
    async fn read_invalid_cpu_governor() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX).join(CPU0_NAME);
        create_dir_all(&base).await.expect("create_dir_all");

        let contents = "rescascade\n";
        write(base.join(CPU_SCALING_GOVERNOR_SUFFIX), contents)
            .await
            .expect("write");

        assert!(get_cpu_scaling_governor().await.is_err());
    }

    #[tokio::test]
    async fn read_cpu_boost_state_cpufreq() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX);
        let boost_path = base.join(CPUFREQ_BOOST_SUFFIX);
        create_dir_all(boost_path.parent().unwrap())
            .await
            .expect("create_dir_all");

        write(&boost_path, b"1\n").await.expect("write");
        assert_eq!(get_cpu_boost_state().await.unwrap(), CPUBoostState::Enabled);

        write(&boost_path, b"0\n").await.expect("write");
        assert_eq!(
            get_cpu_boost_state().await.unwrap(),
            CPUBoostState::Disabled
        );
    }

    #[tokio::test]
    async fn read_invalid_cpu_boost_state_cpufreq() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX);
        let boost_path = base.join(CPUFREQ_BOOST_SUFFIX);
        create_dir_all(boost_path.parent().unwrap())
            .await
            .expect("create_dir_all");

        write(&boost_path, b"2\n").await.expect("write");
        assert!(get_cpu_boost_state().await.is_err());

        tokio::fs::remove_file(&boost_path)
            .await
            .expect("remove_file");
        assert!(get_cpu_boost_state().await.is_err());
    }

    #[tokio::test]
    async fn read_cpu_boost_state_intel_pstate() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(INTEL_PSTATE_PREFIX);
        let no_turbo_path = base.join(INTEL_PSTATE_NO_TURBO_SUFFIX);
        create_dir_all(no_turbo_path.parent().unwrap())
            .await
            .expect("create_dir_all");

        write(&no_turbo_path, b"0\n").await.expect("write");
        assert_eq!(get_cpu_boost_state().await.unwrap(), CPUBoostState::Enabled);

        write(&no_turbo_path, b"1\n").await.expect("write");
        assert_eq!(
            get_cpu_boost_state().await.unwrap(),
            CPUBoostState::Disabled
        );
    }

    #[tokio::test]
    async fn read_invalid_cpu_boost_state_intel_pstate() {
        let _h = testing::start();

        let base = path(CPU_PREFIX).join(INTEL_PSTATE_PREFIX);
        let no_turbo_path = base.join(INTEL_PSTATE_NO_TURBO_SUFFIX);
        create_dir_all(no_turbo_path.parent().unwrap())
            .await
            .expect("create_dir_all");

        write(&no_turbo_path, b"2\n").await.expect("write");
        assert!(get_cpu_boost_state().await.is_err());

        tokio::fs::remove_file(&no_turbo_path)
            .await
            .expect("remove_file");
        assert!(get_cpu_boost_state().await.is_err());
    }

    #[tokio::test]
    async fn read_max_charge_level_acpi_sb() {
        let handle = testing::start();

        let config = DeviceConfig {
            battery_charge_limit: Some(BatteryChargeLimitConfig {
                suggested_minimum_limit: 10,
                method: BatteryChargeLimitMethod::AcpiSb,
            }),
            ..DeviceConfig::default()
        };
        handle.test.set_device_config(config).await;

        let base = path(SB_PATHS[0]).join("BAT1");
        create_dir_all(&base).await.expect("create_dir_all");

        write(base.join("type"), "Battery\n").await.expect("write");

        write(base.join(SB_LIMIT_PATH), "10\n")
            .await
            .expect("write");

        assert_eq!(
            find_battery_charge_path().await.unwrap(),
            path(SB_PATHS[0]).join("BAT1/charge_control_end_threshold")
        );

        assert_eq!(get_max_charge_level().await.unwrap(), 10);

        write(base.join(SB_LIMIT_PATH), "99\n")
            .await
            .expect("write");

        assert_eq!(get_max_charge_level().await.unwrap(), 99);

        assert!(set_max_charge_level(101).await.is_err());
        assert!(set_max_charge_level(-1).await.is_err());
    }

    #[tokio::test]
    async fn read_max_charge_level_acpi_sb_legacy_path() {
        let handle = testing::start();

        let config = DeviceConfig {
            battery_charge_limit: Some(BatteryChargeLimitConfig {
                suggested_minimum_limit: 10,
                method: BatteryChargeLimitMethod::AcpiSb,
            }),
            ..DeviceConfig::default()
        };
        handle.test.set_device_config(config).await;

        let base = path(SB_PATHS[1]).join("BAT1");
        create_dir_all(&base).await.expect("create_dir_all");

        write(base.join("type"), "Battery\n").await.expect("write");

        write(base.join(SB_LIMIT_PATH), "80\n")
            .await
            .expect("write");

        assert_eq!(
            find_battery_charge_path().await.unwrap(),
            path(SB_PATHS[1]).join("BAT1/charge_control_end_threshold")
        );

        assert_eq!(get_max_charge_level().await.unwrap(), 80);
    }

    #[tokio::test]
    async fn read_max_charge_level_charge_types() {
        let handle = testing::start();

        let config = DeviceConfig {
            battery_charge_limit: Some(BatteryChargeLimitConfig {
                suggested_minimum_limit: 80,
                method: BatteryChargeLimitMethod::ChargeTypes {
                    long_life_limit: 80,
                },
            }),
            ..DeviceConfig::default()
        };
        handle.test.set_device_config(config).await;

        let base = path(SB_PATHS[0]).join("BAT1");
        create_dir_all(&base).await.expect("create_dir_all");

        write(base.join("type"), "Battery\n").await.expect("write");

        write(base.join(SB_CHARGE_TYPES_PATH), "[Standard] Long_Life\n")
            .await
            .expect("write");

        assert_eq!(
            find_battery_charge_path().await.unwrap(),
            path(SB_PATHS[0]).join("BAT1/charge_types")
        );

        assert_eq!(get_max_charge_level().await.unwrap(), 0);

        write(base.join(SB_CHARGE_TYPES_PATH), "Standard [Long_Life]\n")
            .await
            .expect("write");

        assert_eq!(get_max_charge_level().await.unwrap(), 80);

        assert!(check_charge_types_limit(90).await.is_ok());
        assert!(check_charge_types_limit(101).await.is_err());
        assert!(check_charge_types_limit(-1).await.is_err());
        assert!(set_max_charge_level(90).await.is_err());
    }

    #[test]
    fn charge_type_for_limit_values() {
        // No limit
        assert_eq!(charge_type_for_limit(0, 80, 50), CHARGE_TYPE_STANDARD);
        assert_eq!(charge_type_for_limit(100, 80, 95), CHARGE_TYPE_STANDARD);
        // At or below the firmware limit
        assert_eq!(charge_type_for_limit(80, 80, 50), CHARGE_TYPE_LONG_LIFE);
        assert_eq!(charge_type_for_limit(60, 80, 90), CHARGE_TYPE_LONG_LIFE);
        // Above the firmware limit
        assert_eq!(charge_type_for_limit(90, 80, 70), CHARGE_TYPE_STANDARD);
        assert_eq!(charge_type_for_limit(90, 80, 89), CHARGE_TYPE_STANDARD);
        assert_eq!(charge_type_for_limit(90, 80, 90), CHARGE_TYPE_LONG_LIFE);
        assert_eq!(charge_type_for_limit(90, 80, 95), CHARGE_TYPE_LONG_LIFE);
    }

    #[tokio::test]
    async fn charge_types_limit_service() {
        let handle = testing::start();

        let config = DeviceConfig {
            battery_charge_limit: Some(BatteryChargeLimitConfig {
                suggested_minimum_limit: 80,
                method: BatteryChargeLimitMethod::ChargeTypes {
                    long_life_limit: 80,
                },
            }),
            ..DeviceConfig::default()
        };
        handle.test.set_device_config(config).await;

        let base = path(SB_PATHS[0]).join("BAT1");
        create_dir_all(&base).await.expect("create_dir_all");
        write(base.join("type"), "Battery\n").await.expect("write");
        let charge_types = base.join(SB_CHARGE_TYPES_PATH);
        let capacity = base.join("capacity");
        write(&charge_types, "[Standard] Long_Life\n")
            .await
            .expect("write");
        write(&capacity, "85\n").await.expect("write");

        let (tx, rx) = watch::channel(None);
        let mut service = ChargeTypesLimitService::init(rx).await.expect("init");

        // Nothing requested yet: leave the firmware setting alone
        service.update().await.expect("update");
        service.shutdown().await.expect("shutdown");
        assert_eq!(
            read_to_string(&charge_types).await.unwrap(),
            "[Standard] Long_Life\n"
        );

        // Below the requested limit: keep charging
        tx.send_replace(Some(90));
        service.update().await.expect("update");
        assert_eq!(
            read_to_string(&charge_types).await.unwrap(),
            "[Standard] Long_Life\n"
        );

        // Hold before shutdown
        service.shutdown().await.expect("shutdown");
        assert_eq!(read_to_string(&charge_types).await.unwrap(), "Long_Life");
        write(&charge_types, "Standard [Long_Life]\n")
            .await
            .expect("write");

        // Charge again after startup, then hold at the limit
        service.update().await.expect("update");
        assert_eq!(read_to_string(&charge_types).await.unwrap(), "Standard");
        write(&charge_types, "[Standard] Long_Life\n")
            .await
            .expect("write");
        write(&capacity, "90\n").await.expect("write");
        service.update().await.expect("update");
        assert_eq!(read_to_string(&charge_types).await.unwrap(), "Long_Life");
        write(&charge_types, "Standard [Long_Life]\n")
            .await
            .expect("write");

        // No limit
        tx.send_replace(Some(0));
        service.update().await.expect("update");
        assert_eq!(read_to_string(&charge_types).await.unwrap(), "Standard");
        write(&charge_types, "[Standard] Long_Life\n")
            .await
            .expect("write");
        service.shutdown().await.expect("shutdown");
        assert_eq!(
            read_to_string(&charge_types).await.unwrap(),
            "[Standard] Long_Life\n"
        );
    }

    #[test]
    fn parse_charge_types_level_selected() {
        assert_eq!(
            parse_charge_types_level("[Standard] Long_Life", 80).unwrap(),
            0
        );
        assert_eq!(
            parse_charge_types_level("Standard [Long_Life]", 80).unwrap(),
            80
        );
        assert_eq!(
            parse_charge_types_level("Fast [Adaptive] Long_Life", 80).unwrap(),
            0
        );
        assert!(parse_charge_types_level("Standard Long_Life", 80).is_err());
    }

    #[test]
    fn parse_max_charge_level_enodata_is_unknown() {
        let err = std::io::Error::from_raw_os_error(Errno::ENODATA as i32);
        assert_eq!(parse_max_charge_level(Err(err)).unwrap(), -1);
    }

    #[tokio::test]
    async fn read_max_charge_level_hwmmon() {
        let handle = testing::start();

        let config = DeviceConfig {
            battery_charge_limit: Some(BatteryChargeLimitConfig {
                suggested_minimum_limit: 10,
                method: BatteryChargeLimitMethod::HwmonAttribute {
                    hwmon: String::from("steamdeck_hwmon"),
                    attribute: String::from("max_battery_charge_level"),
                },
            }),
            ..DeviceConfig::default()
        };
        handle.test.set_device_config(config).await;

        let base = path(HWMON_PREFIX).join("hwmon6");
        create_dir_all(&base).await.expect("create_dir_all");

        write(base.join("name"), "steamdeck_hwmon\n")
            .await
            .expect("write");

        write(base.join("max_battery_charge_level"), "10\n")
            .await
            .expect("write");

        assert_eq!(
            find_battery_charge_path().await.unwrap(),
            path(HWMON_PREFIX).join("hwmon6/max_battery_charge_level")
        );

        assert_eq!(get_max_charge_level().await.unwrap(), 10);

        write(base.join("max_battery_charge_level"), "99\n")
            .await
            .expect("write");

        assert_eq!(get_max_charge_level().await.unwrap(), 99);

        assert!(set_max_charge_level(101).await.is_err());
        assert!(set_max_charge_level(-1).await.is_err());
    }

    #[tokio::test]
    async fn read_available_performance_profiles() {
        let _h = testing::start();

        assert!(
            AcpiPlatformProfileDriver::new("power-driver")
                .await
                .is_err()
        );

        let base = path(PLATFORM_PROFILE_PREFIX).join("platform-profile0");
        create_dir_all(&base).await.unwrap();
        assert!(
            AcpiPlatformProfileDriver::new("power-driver")
                .await
                .is_err()
        );

        write_synced(base.join("name"), b"power-driver\n")
            .await
            .unwrap();
        assert!(
            AcpiPlatformProfileDriver::new("power-driver")
                .await
                .unwrap()
                .get_available_platform_profiles()
                .await
                .is_err()
        );

        write_synced(base.join("choices"), b"a b c\n")
            .await
            .unwrap();
        assert_eq!(
            AcpiPlatformProfileDriver::new("power-driver")
                .await
                .unwrap()
                .get_available_platform_profiles()
                .await
                .unwrap(),
            &["a", "b", "c"]
        );
    }

    #[tokio::test]
    async fn test_cpufreq_write() {
        let _h = testing::start();
        let base = path(CPU_PREFIX).join(CPUFREQ_PREFIX);

        create_dir_all(base.join("policy0")).await.unwrap();
        let range = CpuFreqRange {
            policy: 0,
            range: OptionalRangeConfig {
                min: None,
                max: None,
            },
        };
        range.write_sysfs_contents().await.unwrap();
        assert!(
            read_to_string(base.join(format!("policy0/{CPU_SCALING_MIN_FREQ_SUFFIX}")))
                .await
                .is_err()
        );
        assert!(
            read_to_string(base.join(format!("policy0/{CPU_SCALING_MAX_FREQ_SUFFIX}")))
                .await
                .is_err()
        );

        create_dir_all(base.join("policy1")).await.unwrap();
        let range = CpuFreqRange {
            policy: 1,
            range: OptionalRangeConfig {
                min: Some(1),
                max: None,
            },
        };
        range.write_sysfs_contents().await.unwrap();
        assert_eq!(
            read_to_string(base.join(format!("policy1/{CPU_SCALING_MIN_FREQ_SUFFIX}")))
                .await
                .unwrap(),
            "1"
        );
        assert!(
            read_to_string(base.join(format!("policy1/{CPU_SCALING_MAX_FREQ_SUFFIX}")))
                .await
                .is_err()
        );

        create_dir_all(base.join("policy2")).await.unwrap();
        let range = CpuFreqRange {
            policy: 2,
            range: OptionalRangeConfig {
                min: None,
                max: Some(2),
            },
        };
        range.write_sysfs_contents().await.unwrap();
        assert!(
            read_to_string(base.join(format!("policy2/{CPU_SCALING_MIN_FREQ_SUFFIX}")))
                .await
                .is_err()
        );
        assert_eq!(
            read_to_string(base.join(format!("policy2/{CPU_SCALING_MAX_FREQ_SUFFIX}")))
                .await
                .unwrap(),
            "2"
        );

        create_dir_all(base.join("policy3")).await.unwrap();
        let range = CpuFreqRange {
            policy: 3,
            range: OptionalRangeConfig {
                min: Some(3),
                max: Some(4),
            },
        };
        range.write_sysfs_contents().await.unwrap();
        assert_eq!(
            read_to_string(base.join(format!("policy3/{CPU_SCALING_MIN_FREQ_SUFFIX}")))
                .await
                .unwrap(),
            "3"
        );
        assert_eq!(
            read_to_string(base.join(format!("policy3/{CPU_SCALING_MAX_FREQ_SUFFIX}")))
                .await
                .unwrap(),
            "4"
        );
    }

    #[tokio::test]
    async fn power_station_tracks_configured_performance_profile() {
        let _h = testing::start();
        let manager = PowerStationTdpLimitManager {
            gpu_card_path: StdMutex::new(None),
            platform_profile_name: Some(String::from("amd-pmf")),
            performance_profile: Some(String::from("performance")),
        };
        let base = path(PLATFORM_PROFILE_PREFIX).join("platform-profile-0");
        create_dir_all(&base).await.unwrap();
        write_synced(base.join("name"), b"amd-pmf\n").await.unwrap();
        write_synced(base.join("profile"), b"performance\n")
            .await
            .unwrap();

        assert!(manager.is_performance_profile_active().await.unwrap());

        write_synced(base.join("profile"), b"balanced\n")
            .await
            .unwrap();

        assert!(!manager.is_performance_profile_active().await.unwrap());
    }

    struct MockTdpLimit {
        queue: Sender<()>,
    }

    #[interface(name = "com.steampowered.SteamOSManager1.RootManager")]
    impl MockTdpLimit {
        async fn set_tdp_limit(&mut self, limit: u32) -> fdo::Result<()> {
            let hwmon = path(HWMON_PREFIX);
            write(
                hwmon.join("hwmon5").join(TDP_LIMIT1),
                format!("{limit}000000\n"),
            )
            .await
            .expect("write");
            self.queue.send(()).await.map_err(to_zbus_fdo_error)?;
            Ok(())
        }
    }

    struct MockFanControl {
        fan_speed_tx: Sender<u32>,
        fan_control_state_tx: Sender<u32>,
        fan_control_state: u32,
    }

    #[interface(name = "com.steampowered.SteamOSManager1.RootManager")]
    impl MockFanControl {
        async fn set_tdp_limit(&mut self, limit: u32) -> fdo::Result<()> {
            let hwmon = path(HWMON_PREFIX);
            write(
                hwmon.join("hwmon5").join(TDP_LIMIT1),
                format!("{limit}000000\n"),
            )
            .await
            .map_err(to_zbus_fdo_error)?;
            Ok(())
        }

        async fn set_fan_speed(&mut self, rpm: u32) -> fdo::Result<()> {
            self.fan_speed_tx
                .send(rpm)
                .await
                .map_err(to_zbus_fdo_error)?;
            Ok(())
        }

        #[zbus(property(emits_changed_signal = "false"))]
        async fn fan_control_state(&self) -> u32 {
            self.fan_control_state
        }

        #[zbus(property)]
        async fn set_fan_control_state(&mut self, state: u32) -> fdo::Result<()> {
            self.fan_control_state = state;
            self.fan_control_state_tx
                .send(state)
                .await
                .map_err(to_zbus_fdo_error)?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_low_power_lock() {
        let mut h = testing::start();
        setup().await.expect("setup");

        let connection = h.new_dbus().await.expect("new_dbus");
        h.populate_connections(Connections::Both).await.unwrap();
        let (tx, rx) = unbounded_channel();
        let (fin_tx, fin_rx) = oneshot::channel();
        let (start_tx, start_rx) = oneshot::channel();
        let (reply_tx, mut reply_rx) = channel(1);

        let iface = MockTdpLimit { queue: reply_tx };

        let config = DeviceConfig {
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::AmdgpuHwmon,
                range: Some(RangeConfig { min: 3, max: 15 }),
                download_mode_limit: NonZeroU32::new(6),
                firmware_attribute: None,
                performance_profile: None,
            }),
            ..DeviceConfig::default()
        };
        h.test.set_device_config(config).await;
        let manager = tdp_limit_manager().await.unwrap();

        connection
            .request_name("com.steampowered.SteamOSManager1")
            .await
            .expect("reserve_name");
        let object_server = connection.object_server();
        object_server
            .at("/com/steampowered/SteamOSManager1", iface)
            .await
            .expect("at");

        let mut service = TdpManagerService::new(rx).await.expect("service");
        let task = tokio::spawn(async move {
            start_tx.send(()).unwrap();
            tokio::select! {
                r = service.run() => r,
                _ = fin_rx => Ok(()),
            }
        });
        start_rx.await.expect("start_rx");

        sleep(Duration::from_millis(1)).await;

        tx.send(TdpManagerCommand::SetTdpLimit(15)).unwrap();
        reply_rx.recv().await;
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);

        let (os_tx, os_rx) = oneshot::channel();
        tx.send(TdpManagerCommand::ListDownloadModeHandles(os_tx))
            .unwrap();
        assert!(os_rx.await.unwrap().is_empty());

        let (h_tx, h_rx) = oneshot::channel();
        tx.send(TdpManagerCommand::EnterDownloadMode(
            String::from("test"),
            h_tx,
        ))
        .unwrap();

        {
            let _h = h_rx.await.unwrap().expect("result").expect("handle");
            reply_rx.recv().await;
            assert_eq!(manager.get_tdp_limit().await.unwrap(), 6);

            let (os_tx, os_rx) = oneshot::channel();
            tx.send(TdpManagerCommand::ListDownloadModeHandles(os_tx))
                .unwrap();
            assert_eq!(os_rx.await.unwrap(), [(String::from("test"), 1u32)].into());

            tx.send(TdpManagerCommand::SetTdpLimit(15)).unwrap();
            assert!(tokio::select! {
                _ = reply_rx.recv() => false,
                _ = sleep(Duration::from_millis(2)) => true,
            });
            assert_eq!(manager.get_tdp_limit().await.unwrap(), 6);
        }
        reply_rx.recv().await;
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);

        tx.send(TdpManagerCommand::SetTdpLimit(12)).unwrap();
        reply_rx.recv().await;
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 12);

        let (os_tx, os_rx) = oneshot::channel();
        tx.send(TdpManagerCommand::ListDownloadModeHandles(os_tx))
            .unwrap();
        assert!(os_rx.await.unwrap().is_empty());

        fin_tx.send(()).expect("fin");
        task.await.expect("exit").expect("exit2");
    }

    #[tokio::test]
    async fn test_download_mode_fan_speed() {
        let mut h = testing::start();
        setup().await.expect("setup");

        let connection = h.new_dbus().await.expect("new_dbus");
        h.populate_connections(Connections::Both).await.unwrap();
        let (tx, rx) = unbounded_channel();
        let (fin_tx, fin_rx) = oneshot::channel();
        let (start_tx, start_rx) = oneshot::channel();
        let (fan_speed_tx, mut fan_speed_rx) = channel(1);
        let (fan_control_state_tx, mut fan_control_state_rx) = channel(1);

        let iface = MockFanControl {
            fan_speed_tx,
            fan_control_state_tx,
            fan_control_state: FanControlState::Os as u32,
        };

        let config = DeviceConfig {
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::AmdgpuHwmon,
                range: Some(RangeConfig { min: 3, max: 15 }),
                download_mode_limit: NonZeroU32::new(6),
                firmware_attribute: None,
                performance_profile: None,
            }),
            fan_speed: Some(FanSpeedConfig {
                hwmon: String::from("steamdeck_hwmon"),
                attribute: String::from("fan1_target"),
                download_mode_fan_speed: NonZeroU32::new(2000),
            }),
            ..DeviceConfig::default()
        };
        h.test.set_device_config(config).await;

        connection
            .request_name("com.steampowered.SteamOSManager1")
            .await
            .expect("reserve_name");
        let object_server = connection.object_server();
        object_server
            .at("/com/steampowered/SteamOSManager1", iface)
            .await
            .expect("at");

        let mut service = TdpManagerService::new(rx).await.expect("service");
        let task = tokio::spawn(async move {
            start_tx.send(()).unwrap();
            tokio::select! {
                r = service.run() => r,
                _ = fin_rx => Ok(()),
            }
        });
        start_rx.await.expect("start_rx");

        sleep(Duration::from_millis(1)).await;

        tx.send(TdpManagerCommand::SetTdpLimit(6)).unwrap();

        let (h_tx, h_rx) = oneshot::channel();
        tx.send(TdpManagerCommand::EnterDownloadMode(
            String::from("test"),
            h_tx,
        ))
        .unwrap();

        {
            let _h = h_rx.await.unwrap().expect("result").expect("handle");

            assert_eq!(
                fan_control_state_rx.recv().await.unwrap(),
                FanControlState::Bios as u32
            );
            assert_eq!(fan_speed_rx.recv().await.unwrap(), 2000);
        }

        assert_eq!(
            fan_control_state_rx.recv().await.unwrap(),
            FanControlState::Os as u32
        );

        fin_tx.send(()).expect("fin");
        task.await.expect("exit").expect("exit2");
    }

    #[tokio::test]
    async fn test_disabled_low_power_lock() {
        let mut h = testing::start();
        setup().await.expect("setup");

        let connection = h.new_dbus().await.expect("new_dbus");
        h.populate_connections(Connections::Both).await.unwrap();
        let (tx, rx) = unbounded_channel();
        let (fin_tx, fin_rx) = oneshot::channel();
        let (start_tx, start_rx) = oneshot::channel();
        let (reply_tx, mut reply_rx) = channel(1);

        let iface = MockTdpLimit { queue: reply_tx };

        let config = DeviceConfig {
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::AmdgpuHwmon,
                range: Some(RangeConfig { min: 3, max: 15 }),
                download_mode_limit: None,
                firmware_attribute: None,
                performance_profile: None,
            }),
            ..DeviceConfig::default()
        };
        h.test.set_device_config(config).await;
        let manager = tdp_limit_manager().await.unwrap();

        connection
            .request_name("com.steampowered.SteamOSManager1")
            .await
            .expect("reserve_name");
        let object_server = connection.object_server();
        object_server
            .at("/com/steampowered/SteamOSManager1", iface)
            .await
            .expect("at");

        let mut service = TdpManagerService::new(rx).await.expect("service");
        let task = tokio::spawn(async move {
            start_tx.send(()).unwrap();
            tokio::select! {
                r = service.run() => r,
                _ = fin_rx => Ok(()),
            }
        });
        start_rx.await.expect("start_rx");

        sleep(Duration::from_millis(1)).await;

        tx.send(TdpManagerCommand::SetTdpLimit(15)).unwrap();
        reply_rx.recv().await;
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);

        let (os_tx, os_rx) = oneshot::channel();
        tx.send(TdpManagerCommand::ListDownloadModeHandles(os_tx))
            .unwrap();
        assert!(os_rx.await.unwrap().is_empty());

        let (h_tx, h_rx) = oneshot::channel();
        tx.send(TdpManagerCommand::EnterDownloadMode(
            String::from("test"),
            h_tx,
        ))
        .unwrap();

        let h = h_rx.await.unwrap().expect("result");
        assert!(h.is_none());

        fin_tx.send(()).expect("fin");
        task.await.expect("exit").expect("exit2");
    }

    #[tokio::test]
    async fn test_firmware_attribute_tdp_limiter() {
        let mut h = testing::start();
        setup().await.expect("setup");

        _ = h.new_dbus().await.expect("new_dbus");
        let config = DeviceConfig {
            performance_profile: Some(PerformanceProfileConfig {
                driver: PlatformProfileDriverConfig::Acpi {
                    name: String::from("platform-profile0"),
                },
                suggested_default: String::from("custom"),
            }),
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::FirmwareAttribute,
                range: Some(RangeConfig { min: 3, max: 15 }),
                download_mode_limit: None,
                firmware_attribute: Some(FirmwareAttributeConfig {
                    attribute: String::from("tdp0"),
                    performance_profile: Some(String::from("custom")),
                }),
                performance_profile: None,
            }),
            ..DeviceConfig::default()
        };
        h.test.set_device_config(config).await;
        h.populate_connections(Connections::System).await.unwrap();

        let attributes_base = path(FirmwareAttributeLimitManager::PREFIX)
            .join("tdp0")
            .join("attributes");
        let spl_base = attributes_base.join(FirmwareAttributeLimitManager::SPL_SUFFIX);
        let sppt_base = attributes_base.join(FirmwareAttributeLimitManager::SPPT_SUFFIX);
        let fppt_base = attributes_base.join(FirmwareAttributeLimitManager::FPPT_SUFFIX);
        create_dir_all(&spl_base).await.unwrap();
        write_synced(spl_base.join("current_value"), b"10\n")
            .await
            .unwrap();
        create_dir_all(&sppt_base).await.unwrap();
        write_synced(sppt_base.join("current_value"), b"10\n")
            .await
            .unwrap();
        create_dir_all(&fppt_base).await.unwrap();
        write_synced(fppt_base.join("current_value"), b"10\n")
            .await
            .unwrap();

        write_synced(spl_base.join("min_value"), b"6\n")
            .await
            .unwrap();
        write_synced(spl_base.join("max_value"), b"20\n")
            .await
            .unwrap();
        write_synced(sppt_base.join("min_value"), b"8\n")
            .await
            .unwrap();
        write_synced(fppt_base.join("min_value"), b"9\n")
            .await
            .unwrap();

        let platform_profile_base = path(PLATFORM_PROFILE_PREFIX).join("platform-profile0");
        create_dir_all(&platform_profile_base).await.unwrap();
        write_synced(platform_profile_base.join("name"), b"platform-profile0\n")
            .await
            .unwrap();
        write_synced(platform_profile_base.join("profile"), b"custom\n")
            .await
            .unwrap();

        let manager = tdp_limit_manager().await.unwrap();

        assert!(manager.is_active().await.unwrap());
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 10);

        manager.set_tdp_limit(15).await.unwrap();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);
        assert_eq!(
            read_to_string(spl_base.join("current_value"))
                .await
                .unwrap(),
            "15"
        );
        assert_eq!(
            read_to_string(sppt_base.join("current_value"))
                .await
                .unwrap(),
            "15"
        );
        assert_eq!(
            read_to_string(fppt_base.join("current_value"))
                .await
                .unwrap(),
            "15"
        );

        manager.set_tdp_limit(25).await.unwrap_err();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);

        manager.set_tdp_limit(7).await.unwrap();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 7);
        assert_eq!(
            read_to_string(spl_base.join("current_value"))
                .await
                .unwrap(),
            "7"
        );
        assert_eq!(
            read_to_string(sppt_base.join("current_value"))
                .await
                .unwrap(),
            "8"
        );
        assert_eq!(
            read_to_string(fppt_base.join("current_value"))
                .await
                .unwrap(),
            "9"
        );

        manager.set_tdp_limit(2).await.unwrap_err();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 7);

        write_synced(platform_profile_base.join("profile"), b"balanced\n")
            .await
            .unwrap();

        manager.set_tdp_limit(10).await.unwrap_err();
    }

    #[tokio::test]
    async fn test_firmware_attribute_tdp_limiter_no_profile() {
        let mut h = testing::start();
        setup().await.expect("setup");

        _ = h.new_dbus().await.expect("new_dbus");
        let config = DeviceConfig {
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::FirmwareAttribute,
                range: Some(RangeConfig { min: 3, max: 15 }),
                download_mode_limit: None,
                firmware_attribute: Some(FirmwareAttributeConfig {
                    attribute: String::from("tdp0"),
                    performance_profile: None,
                }),
                performance_profile: None,
            }),
            ..DeviceConfig::default()
        };
        h.test.set_device_config(config).await;
        h.populate_connections(Connections::System).await.unwrap();

        let attributes_base = path(FirmwareAttributeLimitManager::PREFIX)
            .join("tdp0")
            .join("attributes");
        let spl_base = attributes_base.join(FirmwareAttributeLimitManager::SPL_SUFFIX);
        let sppt_base = attributes_base.join(FirmwareAttributeLimitManager::SPPT_SUFFIX);
        let fppt_base = attributes_base.join(FirmwareAttributeLimitManager::FPPT_SUFFIX);
        create_dir_all(&spl_base).await.unwrap();
        write_synced(spl_base.join("current_value"), b"10\n")
            .await
            .unwrap();
        create_dir_all(&sppt_base).await.unwrap();
        write_synced(sppt_base.join("current_value"), b"10\n")
            .await
            .unwrap();
        create_dir_all(&fppt_base).await.unwrap();
        write_synced(fppt_base.join("current_value"), b"10\n")
            .await
            .unwrap();

        write_synced(spl_base.join("min_value"), b"6\n")
            .await
            .unwrap();
        write_synced(spl_base.join("max_value"), b"20\n")
            .await
            .unwrap();
        write_synced(sppt_base.join("min_value"), b"8\n")
            .await
            .unwrap();
        write_synced(fppt_base.join("min_value"), b"9\n")
            .await
            .unwrap();

        let manager = tdp_limit_manager().await.unwrap();

        assert!(manager.is_active().await.unwrap());
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 10);

        manager.set_tdp_limit(15).await.unwrap();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);
        assert_eq!(
            read_to_string(spl_base.join("current_value"))
                .await
                .unwrap(),
            "15"
        );
        assert_eq!(
            read_to_string(sppt_base.join("current_value"))
                .await
                .unwrap(),
            "15"
        );
        assert_eq!(
            read_to_string(fppt_base.join("current_value"))
                .await
                .unwrap(),
            "15"
        );

        manager.set_tdp_limit(25).await.unwrap_err();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);

        manager.set_tdp_limit(7).await.unwrap();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 7);
        assert_eq!(
            read_to_string(spl_base.join("current_value"))
                .await
                .unwrap(),
            "7"
        );
        assert_eq!(
            read_to_string(sppt_base.join("current_value"))
                .await
                .unwrap(),
            "8"
        );
        assert_eq!(
            read_to_string(fppt_base.join("current_value"))
                .await
                .unwrap(),
            "9"
        );

        manager.set_tdp_limit(2).await.unwrap_err();
        assert_eq!(manager.get_tdp_limit().await.unwrap(), 7);
    }

    #[tokio::test]
    async fn test_custom_profile_binding() {
        let h = testing::start();

        setup_devfreq_powersave(&h).await.unwrap();

        let mut config = device_config().await.unwrap().unwrap();
        config.performance_profile = Some(PerformanceProfileConfig {
            suggested_default: String::from("Performance"),
            driver: PlatformProfileDriverConfig::Custom {
                profiles: HashMap::from_iter([
                    (
                        String::from("Performance"),
                        CustomPerformanceProfile {
                            cpufreq: Vec::new(),
                            gpu_performance_level: None,
                        },
                    ),
                    (
                        String::from("Powersave"),
                        CustomPerformanceProfile {
                            cpufreq: Vec::new(),
                            gpu_performance_level: Some(String::from("powersave")),
                        },
                    ),
                ]),
            },
        });
        h.test.set_device_config(config).await;

        let gpu_driver = gpu_performance_level_driver().await.unwrap();
        let platform_profile_driver = platform_profile_driver().await.unwrap();

        assert_eq!(
            gpu_driver
                .lock()
                .await
                .get_performance_level()
                .await
                .unwrap(),
            GpuPerformanceLevel::Devfreq(DevfreqPerformanceLevel::Auto)
        );
        assert_eq!(
            platform_profile_driver
                .lock()
                .await
                .get_platform_profile()
                .await
                .unwrap(),
            "Performance"
        );

        let levels = HashSet::<GpuPerformanceLevel>::from_iter(
            gpu_driver
                .lock()
                .await
                .get_available_performance_levels()
                .await
                .unwrap()
                .into_iter(),
        );
        assert_eq!(
            levels,
            HashSet::from_iter([
                GpuPerformanceLevel::Devfreq(DevfreqPerformanceLevel::Auto),
                GpuPerformanceLevel::Devfreq(DevfreqPerformanceLevel::Powersave),
                GpuPerformanceLevel::Devfreq(DevfreqPerformanceLevel::Manual)
            ])
        );

        let levels = HashSet::<String>::from_iter(
            platform_profile_driver
                .lock()
                .await
                .get_available_platform_profiles()
                .await
                .unwrap()
                .into_iter(),
        );
        assert_eq!(
            levels,
            HashSet::from_iter([String::from("Performance"), String::from("Powersave")])
        );

        platform_profile_driver
            .lock()
            .await
            .set_platform_profile("Powersave")
            .await
            .unwrap();

        assert_eq!(
            gpu_driver
                .lock()
                .await
                .get_performance_level()
                .await
                .unwrap(),
            GpuPerformanceLevel::Devfreq(DevfreqPerformanceLevel::Powersave)
        );
        assert_eq!(
            platform_profile_driver
                .lock()
                .await
                .get_platform_profile()
                .await
                .unwrap(),
            "Powersave"
        );

        platform_profile_driver
            .lock()
            .await
            .set_platform_profile("Performance")
            .await
            .unwrap();

        assert_eq!(
            gpu_driver
                .lock()
                .await
                .get_performance_level()
                .await
                .unwrap(),
            GpuPerformanceLevel::Devfreq(DevfreqPerformanceLevel::Auto)
        );
        assert_eq!(
            platform_profile_driver
                .lock()
                .await
                .get_platform_profile()
                .await
                .unwrap(),
            "Performance"
        );
    }

    #[tokio::test]
    async fn test_tdp_limiting_disabled() {
        let mut h = testing::start();
        setup().await.expect("setup");

        let connection = h.new_dbus().await.expect("new_dbus");
        let config = DeviceConfig {
            tdp_limit: Some(TdpLimitConfig {
                method: TdpLimitingMethod::None,
                range: None,
                download_mode_limit: None,
                firmware_attribute: None,
                performance_profile: None,
            }),
            ..DeviceConfig::default()
        };
        h.test.set_device_config(config).await;

        assert!(tdp_limit_manager(&connection).await.is_err());
    }
}
