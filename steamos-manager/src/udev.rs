/*
 * Copyright © 2023 Collabora Ltd.
 * Copyright © 2024 Valve Software
 *
 * SPDX-License-Identifier: MIT
 */

use anyhow::{Result, anyhow, bail, ensure};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::select;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedSender, channel, unbounded_channel};
use tokio::task::{JoinHandle, spawn};
use tokio::time::{Instant, sleep};
use tracing::debug;
use udev::{Event, EventType, MonitorBuilder};
use zbus::object_server::{InterfaceRef, SignalEmitter};
use zbus::{self, Connection, interface};

use crate::Service;
use crate::manager::user::TdpLimit1;

const PATH: &str = "/com/steampowered/SteamOSManager1";

pub(crate) struct UdevMonitor
where
    Self: 'static + Send,
{
    shutdown_sender: Sender<()>,
    shutdown_receiver: Option<Receiver<()>>,
    udev_object: InterfaceRef<UdevDbusObject>,
}

struct UdevDbusObject
where
    Self: 'static + Send, {}

#[derive(Debug)]
enum UdevEvent {
    MainsChanged,
    OverCurrent {
        devpath: String,
        port: String,
        count: u64,
    },
}

impl Service for UdevMonitor {
    const NAME: &'static str = "udev-monitor";

    async fn run(&mut self) -> Result<()> {
        let (ev_sender, mut ev_receiver) = unbounded_channel();
        let shutdown_receiver = self
            .shutdown_receiver
            .take()
            .ok_or(anyhow!("UdevMonitor cannot be run twice"))?;
        let mut handle = spawn(run_udev(ev_sender, shutdown_receiver));

        loop {
            let handle = &mut handle;
            let ev = tokio::select! {
                r = handle => break r?,
                r = ev_receiver.recv() => r.ok_or(anyhow!("udev event pipe broke"))?,
            };
            match ev {
                UdevEvent::MainsChanged => {
                    let connection = self.udev_object.signal_emitter().connection();
                    if let Err(e) = TdpLimit1::notify_range(connection).await {
                        debug!("Could not refresh TDP bounds: {e}");
                    }
                }
                UdevEvent::OverCurrent {
                    devpath,
                    port,
                    count,
                } => {
                    UdevDbusObject::usb_over_current(
                        self.udev_object.signal_emitter(),
                        devpath.as_str(),
                        port.as_str(),
                        count,
                    )
                    .await?;
                }
            }
        }
    }

    async fn shutdown(&mut self) -> Result<()> {
        let _ = self.shutdown_sender.send(()).await;
        Ok(())
    }
}

impl UdevMonitor {
    pub async fn init(connection: &Connection) -> Result<UdevMonitor> {
        let object_server = connection.object_server();
        ensure!(
            object_server.at(PATH, UdevDbusObject {}).await?.is_none(),
            "Could not register UdevEvents1"
        );
        let udev_object: InterfaceRef<UdevDbusObject> = object_server.interface(PATH).await?;
        let (shutdown_sender, shutdown_receiver) = channel(1);
        Ok(UdevMonitor {
            udev_object,
            shutdown_sender,
            shutdown_receiver: Some(shutdown_receiver),
        })
    }
}

#[interface(name = "com.steampowered.SteamOSManager1.UdevEvents1")]
impl UdevDbusObject {
    #[zbus(signal)]
    async fn usb_over_current(
        signal_ctxt: &SignalEmitter<'_>,
        devpath: &str,
        port: &str,
        count: u64,
    ) -> zbus::Result<()>;
}

async fn run_udev(tx: UnboundedSender<UdevEvent>, mut shutdown_rx: Receiver<()>) -> Result<()> {
    let monitor = MonitorBuilder::new()?
        .match_subsystem_devtype("usb", "usb_interface")?
        .match_subsystem("power_supply")?
        .listen()?;
    let fd = unsafe {
        AsyncFd::register_with_interest(monitor.as_raw_fd(), Interest::READABLE | Interest::ERROR)?
    };
    let mut iter = monitor.iter();
    // Firmware can update the SPL range shortly after the mains event.
    // Coalesce a burst of changes without blocking USB event handling.
    let settle = sleep(Duration::ZERO);
    tokio::pin!(settle);
    let mut pending = false;
    loop {
        select! {
            guard = fd.ready(Interest::READABLE) => {
                let mut guard = guard?;
                for ev in iter.by_ref() {
                    match ev.subsystem().and_then(|s| s.to_str()) {
                        Some("usb") => process_usb_event(&ev, &tx)?,
                        Some("power_supply")
                            if ev.property_value("POWER_SUPPLY_TYPE") == Some("Mains".as_ref()) =>
                        {
                            settle.as_mut().reset(Instant::now() + Duration::from_secs(1));
                            pending = true;
                        }
                        _ => {}
                    }
                };
                guard.clear_ready();
            },
            _ = &mut settle, if pending => {
                pending = false;
                tx.send(UdevEvent::MainsChanged)?;
            },
            _ = shutdown_rx.recv() => break Ok(()),
            _ = fd.ready(Interest::ERROR) => bail!("Event poller encountered unknown flags"),
        }
    }
}

pub(crate) fn single_poll<F>(
    subsystem: &str,
    callback: F,
    timeout: Duration,
) -> Result<JoinHandle<Result<PathBuf>>>
where
    F: Fn(&Event) -> bool + Send + 'static,
{
    let monitor = MonitorBuilder::new()?
        .match_subsystem(subsystem)?
        .listen()?;
    let handle = spawn(async move {
        let fd = unsafe {
            AsyncFd::register_with_interest(
                monitor.as_raw_fd(),
                Interest::READABLE | Interest::ERROR,
            )?
        };
        let mut iter = monitor.iter();
        loop {
            select! {
                () = sleep(timeout) => bail!("Udev poller timed out"),
                guard = fd.ready(Interest::READABLE) => {
                    let mut guard = guard?;
                    for ev in iter.by_ref() {
                        if callback(&ev) {
                            return Ok(ev.syspath().to_path_buf());
                        }
                    };
                    guard.clear_ready();
                },
                _ = fd.ready(Interest::ERROR) => bail!("Udev poller encountered unknown flags"),
            };
        }
    });
    Ok(handle)
}

fn process_usb_event(ev: &Event, tx: &UnboundedSender<UdevEvent>) -> Result<()> {
    debug!("Got USB event {ev:?}");
    if ev.event_type() != EventType::Change {
        return Ok(());
    }
    let port = match ev.property_value("OVER_CURRENT_PORT") {
        None => return Ok(()),
        Some(port) => port.to_string_lossy().to_string(),
    };
    let count: u64 = match ev.property_value("OVER_CURRENT_COUNT") {
        None => return Ok(()),
        Some(count) => count.to_string_lossy().parse()?,
    };
    let devpath = ev.devpath().to_string_lossy().to_string();
    tx.send(UdevEvent::OverCurrent {
        devpath,
        port,
        count,
    })?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use std::time::Duration;
    use tokio::time::sleep;
    use zbus::object_server::Interface;

    use crate::testing;

    #[tokio::test]
    async fn test_interface_matches() {
        let mut handle = testing::start();
        let connection = handle.new_dbus().await.expect("new_dbus");
        sleep(Duration::from_millis(1)).await;
        let object_server = connection.object_server();
        object_server.at(PATH, UdevDbusObject {}).await.expect("at");

        let remote =
            testing::InterfaceIntrospection::from_remote::<UdevDbusObject, _>(&connection, PATH)
                .await
                .expect("remove");
        let local = testing::InterfaceIntrospection::from_local(
            "../data/interfaces/com.steampowered.SteamOSManager1.xml",
            UdevDbusObject::name().to_string(),
        )
        .await
        .expect("local");
        assert!(remote.compare(&local));
    }
}
