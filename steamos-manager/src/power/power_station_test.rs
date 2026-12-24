/*
 * SPDX-License-Identifier: MIT
 */

use zbus::{OwnedObjectPath, fdo};

use super::{TdpLimitManager, power_station_profile_manager};
use crate::testing::{self, Connections};

const GPU_PATH: &str = "/org/shadowblip/Performance/GPU";
const CARD_PATH: &str = "/org/shadowblip/Performance/GPU/card0";

#[derive(Debug, PartialEq)]
enum Request {
    Paired(f64, f64),
    Tdp(f64),
    Boost(f64),
}

struct Gpu;

#[zbus::interface(name = "org.shadowblip.GPU")]
impl Gpu {
    fn enumerate_cards(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(CARD_PATH).unwrap()]
    }
}

struct Card;

#[zbus::interface(name = "org.shadowblip.GPU.Card")]
impl Card {
    #[zbus(property)]
    fn class(&self) -> &str {
        "dedicated"
    }
}

struct Tdp {
    paired_result: fdo::Result<()>,
    requests: Vec<Request>,
}

#[zbus::interface(name = "org.shadowblip.GPU.Card.TDP")]
impl Tdp {
    #[zbus(property)]
    fn min_tdp(&self) -> f64 {
        3.4
    }

    #[zbus(property)]
    fn max_tdp(&self) -> f64 {
        15.6
    }

    #[zbus(property)]
    fn max_boost(&self) -> f64 {
        4.6
    }

    #[zbus(property, name = "TDP")]
    fn tdp(&self) -> f64 {
        15.6
    }

    #[zbus(property, name = "TDP")]
    fn set_tdp(&mut self, tdp: f64) {
        self.requests.push(Request::Tdp(tdp));
    }

    #[zbus(property)]
    fn set_boost(&mut self, boost: f64) {
        self.requests.push(Request::Boost(boost));
    }

    #[zbus(name = "SetTDPAndBoost")]
    fn set_tdp_and_boost(&mut self, tdp: f64, boost: f64) -> fdo::Result<()> {
        self.requests.push(Request::Paired(tdp, boost));
        self.paired_result.clone()
    }
}

async fn set_limit(
    limit: u32,
    paired_result: fdo::Result<()>,
) -> (anyhow::Result<()>, Vec<Request>) {
    let mut test = testing::start();
    let service = test.new_dbus().await.unwrap();
    let server = service.object_server();
    server.at(GPU_PATH, Gpu).await.unwrap();
    server.at(CARD_PATH, Card).await.unwrap();
    server
        .at(
            CARD_PATH,
            Tdp {
                paired_result,
                requests: Vec::new(),
            },
        )
        .await
        .unwrap();
    service
        .request_name("org.shadowblip.PowerStation")
        .await
        .unwrap();
    let client = test.new_connection().await.unwrap();
    test.populate_connections(Connections::CustomSystem(client))
        .await
        .unwrap();

    let manager = power_station_profile_manager();
    assert_eq!(manager.get_tdp_limit().await.unwrap(), 15);
    let result = manager.set_tdp_limit(limit).await;
    let tdp = server.interface::<_, Tdp>(CARD_PATH).await.unwrap();
    let requests = std::mem::take(&mut tdp.get_mut().await.requests);
    (result, requests)
}

#[tokio::test]
async fn writes_tdp_and_max_boost_together() {
    let (result, requests) = set_limit(15, Ok(())).await;
    result.unwrap();
    assert_eq!(requests, [Request::Paired(15.0, 4.6)]);
}

#[tokio::test]
async fn falls_back_if_paired_method_is_missing_or_unsupported() {
    for error in [
        fdo::Error::UnknownMethod("SetTDPAndBoost".into()),
        fdo::Error::NotSupported("This GPU does not support paired writes".into()),
    ] {
        let (result, requests) = set_limit(15, Err(error)).await;
        result.unwrap();
        assert_eq!(
            requests,
            [
                Request::Paired(15.0, 4.6),
                Request::Tdp(15.0),
                Request::Boost(4.6),
            ]
        );
    }
}

#[tokio::test]
async fn propagates_paired_write_failure_without_retry() {
    let expected = fdo::Error::Failed("TDP written, boost write failed".into());
    let (result, requests) = set_limit(15, Err(expected.clone())).await;
    let error = result.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<zbus::Error>(),
        Some(zbus::Error::FDO(error)) if **error == expected
    ));
    assert_eq!(requests, [Request::Paired(15.0, 4.6)]);
}

#[tokio::test]
async fn rejects_out_of_range_tdp_before_writing() {
    for limit in [3, 16] {
        let (result, requests) = set_limit(limit, Ok(())).await;
        assert!(result.is_err());
        assert!(requests.is_empty());
    }
}
