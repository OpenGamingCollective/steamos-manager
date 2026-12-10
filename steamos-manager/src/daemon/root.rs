/*
 * Copyright © 2023 Collabora Ltd.
 * Copyright © 2024 Valve Software
 *
 * SPDX-License-Identifier: MIT
 */

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::sync::mpsc::Sender;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::subscriber::set_global_default;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, Registry, fmt};

use crate::daemon::{Daemon, DaemonCommand, DaemonContext, channel, set_root, system_connection};
use crate::ds_inhibit::Inhibitor;
use crate::inputplumber::DeckService;
use crate::manager::root::SteamOSManager;
use crate::path;
use crate::power::ChargeTypesLimitService;
use crate::sls::ftrace::Ftrace;
use crate::sls::{LogLayer, LogReceiver};
use crate::sysfs::SysfsWriterService;

#[derive(Copy, Clone, Default, Deserialize, Debug)]
#[serde(default)]
pub(crate) struct RootConfig {
    pub services: RootServicesConfig,
}

#[derive(Copy, Clone, Default, Deserialize, Debug)]
pub(crate) struct RootServicesConfig {}

#[derive(Copy, Clone, Default, Deserialize, Serialize, Debug)]
#[serde(default)]
pub(crate) struct RootState {
    pub services: RootServicesState,
}

#[derive(Copy, Clone, Default, Deserialize, Serialize, Debug)]
pub(crate) struct RootServicesState {
    pub ds_inhibit: DsInhibit,
    #[serde(default)]
    pub battery_charge_limit: BatteryChargeLimitState,
}

#[derive(Debug)]
pub(crate) enum RootCommand {
    SetDsInhibit(bool),
    GetDsInhibit(oneshot::Sender<bool>),
    SetChargeTypesLimit(i32),
    GetChargeTypesLimit(oneshot::Sender<Option<i32>>),
}

#[derive(Copy, Clone, Default, Deserialize, Serialize, Debug)]
pub(crate) struct BatteryChargeLimitState {
    /// Limit requested for the charge_types method; firmware cannot report it
    pub charge_types_limit: Option<i32>,
}

#[derive(Copy, Clone, Deserialize, Serialize, Debug)]
pub(crate) struct DsInhibit {
    pub enabled: bool,
}

impl Default for DsInhibit {
    fn default() -> DsInhibit {
        DsInhibit { enabled: true }
    }
}

pub(crate) struct RootContext {
    state: RootState,
    channel: Sender<Command>,

    ds_inhibit: Option<CancellationToken>,
    charge_types_limit: Option<watch::Sender<Option<i32>>>,
}

impl RootContext {
    pub(crate) fn new(channel: Sender<Command>) -> RootContext {
        RootContext {
            state: RootState::default(),
            channel,
            ds_inhibit: None,
            charge_types_limit: None,
        }
    }

    async fn reload_ds_inhibit(&mut self, daemon: &mut Daemon<RootContext>) -> Result<()> {
        match (
            self.state.services.ds_inhibit.enabled,
            self.ds_inhibit.as_ref(),
        ) {
            (false, Some(handle)) => {
                handle.cancel();
                self.ds_inhibit = None;
            }
            (true, None) => {
                let inhibitor = Inhibitor::init().await?;
                self.ds_inhibit = Some(daemon.add_service(inhibitor));
            }
            _ => (),
        }
        Ok(())
    }
}

impl DaemonContext for RootContext {
    type State = RootState;
    type Config = RootConfig;
    type Command = RootCommand;

    fn user_config_path() -> Result<PathBuf> {
        Ok(path("/etc/steamos-manager"))
    }

    fn system_config_path() -> Result<PathBuf> {
        Ok(path("/usr/share/steamos-manager/system.d"))
    }

    fn state(&self) -> &RootState {
        &self.state
    }

    async fn start(
        &mut self,
        state: RootState,
        _config: RootConfig,
        daemon: &mut Daemon<RootContext>,
    ) -> Result<()> {
        self.state = state;

        let ftrace = Ftrace::init().await?;
        daemon.add_service(ftrace);

        let ip = DeckService::init().await?;
        daemon.add_service(ip);

        let sysfs = SysfsWriterService::init()?;
        daemon.add_service(sysfs);

        self.reload_ds_inhibit(daemon).await?;

        let (tx, rx) = watch::channel(self.state.services.battery_charge_limit.charge_types_limit);
        if let Some(service) = ChargeTypesLimitService::init(rx).await {
            daemon.add_service(service);
            self.charge_types_limit = Some(tx);
        }

        Ok(())
    }

    async fn reload(
        &mut self,
        _config: RootConfig,
        _daemon: &mut Daemon<RootContext>,
    ) -> Result<()> {
        // Nothing to do yet
        Ok(())
    }

    async fn handle_command(
        &mut self,
        cmd: RootCommand,
        daemon: &mut Daemon<RootContext>,
    ) -> Result<()> {
        match cmd {
            RootCommand::SetDsInhibit(enable) => {
                self.state.services.ds_inhibit.enabled = enable;
                self.reload_ds_inhibit(daemon).await?;
                self.channel.send(DaemonCommand::WriteState).await?;
            }
            RootCommand::GetDsInhibit(sender) => {
                let _ = sender.send(self.ds_inhibit.is_some());
            }
            RootCommand::SetChargeTypesLimit(limit) => {
                self.state.services.battery_charge_limit.charge_types_limit = Some(limit);
                if let Some(tx) = self.charge_types_limit.as_ref() {
                    tx.send_replace(Some(limit));
                }
                self.channel.send(DaemonCommand::WriteState).await?;
            }
            RootCommand::GetChargeTypesLimit(sender) => {
                let _ = sender.send(self.state.services.battery_charge_limit.charge_types_limit);
            }
        }
        Ok(())
    }
}

pub(crate) type Command = DaemonCommand<RootCommand>;

pub async fn daemon() -> Result<()> {
    // This daemon is responsible for creating a dbus api that steam client can use to do various OS
    // level things. It implements com.steampowered.SteamOSManager1.RootManager interface

    set_root(true);
    let stdout_log = fmt::layer();
    let subscriber = Registry::default()
        .with(stdout_log)
        .with(EnvFilter::from_default_env());
    let (tx, rx) = channel::<RootContext>();

    let connection = match system_connection().await {
        Ok(c) => c,
        Err(e) => {
            let _guard = tracing::subscriber::set_default(subscriber);
            error!("Error connecting to DBus: {}", e);
            bail!(e);
        }
    };
    let manager = SteamOSManager::new(tx.clone()).await?;
    connection
        .object_server()
        .at("/com/steampowered/SteamOSManager1", manager)
        .await?;

    let log_receiver = LogReceiver::new().await?;
    let remote_logger = LogLayer::new(&log_receiver);
    let subscriber = subscriber.with(remote_logger);
    set_global_default(subscriber)?;

    let context = RootContext::new(tx);
    let mut daemon = Daemon::new(connection.clone(), rx).await?;
    daemon.add_service(log_receiver);

    daemon.run(context).await
}
