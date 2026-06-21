//! Wi-Fi AP + Station (APSTA) coexistence central driver.
//!
//! Brings the radio up in [`Config::AccessPointStation`] so the node runs a
//! soft-AP (that a peer device associates to) while simultaneously associating
//! to an upstream AP as a station. Only the station side gets an embassy-net /
//! DHCP stack; the AP side is L2-only — its sole purpose here is to let the
//! peer associate and transmit frames, which the Wi-Fi driver turns into CSI
//! samples delivered out-of-band via the global CSI channel.
//!
//! Single-radio constraint: in coexistence the soft-AP follows the station's
//! channel, so the peer must join on the upstream AP's channel. Any channel set
//! on the `AccessPointConfig` is ignored by the driver.
//!
//! ## CSI source filtering is the caller's job
//!
//! The CSI callback is **global** — it fires for every frame the radio receives
//! on the shared channel: the upstream AP's beacons/data, the peer's frames,
//! and any other traffic overheard on that channel. This crate does **not**
//! filter by source. Every delivered
//! [`CSIDataPacket`](crate::csi::CSIDataPacket) carries the frame's source MAC
//! in its `mac` field, so isolate your peer in your own consumer
//! ([`set_csi_callback`](crate::set_csi_callback) or
//! [`CSINodeClient::next_csi_packet`](crate::CSINodeClient::next_csi_packet)):
//!
//! ```ignore
//! const PEER_MAC: [u8; 6] = [/* the peer ESP32's STA MAC */];
//! set_csi_callback(|pkt| {
//!     if pkt.mac == PEER_MAC {
//!         // process CSI from the peer only
//!     }
//! });
//! ```
//!
//! The station connection itself (associate / reconnect / recovery) is driven
//! by [`run_sta_connect`](crate::central::sta::run_sta_connect), reused from the
//! pure-station path — APSTA differs only in the [`Config`] set here.

use embassy_net::{Runner, Stack};
use esp_radio::wifi::{Config, Interface, WifiController};

use crate::WifiApStationConfig;
use crate::central::sta::build_sta_stack;
use crate::log_ln;
use crate::StaAddrMode;

/// Initialize the station interface and bring the controller up in APSTA mode.
///
/// Sets [`Config::AccessPointStation`] — which starts the soft-AP (beaconing /
/// accepting associations) alongside the station — and returns the station
/// network stack + runner. The AP side intentionally has no IP stack (see the
/// module docs). The station is connected later by the run loop via
/// `connect_async`.
pub fn apsta_init<'a>(
    sta_interface: &'a mut Interface<'static>,
    config: &WifiApStationConfig,
    controller: &mut WifiController<'static>,
) -> (Stack<'a>, Runner<'a, &'a mut Interface<'static>>) {
    // The APSTA node's station side associates to a real upstream AP, which
    // provides DHCP — so it uses DHCP addressing. (Static/broadcast is only for
    // the *peer* joining this node's IP-less soft-AP.)
    let (sta_stack, sta_runner) = build_sta_stack(sta_interface, StaAddrMode::Dhcp);

    // Configure simultaneous AP + Station. The station config drives the
    // (shared) channel; the AP follows it.
    let apsta_config =
        Config::AccessPointStation(config.client_config.clone(), config.ap_config.clone());
    match controller.set_config(&apsta_config) {
        Ok(_) => log_ln!("APSTA Configuration Set: {:?}", config),
        Err(_) => {
            log_ln!("APSTA Configuration Error");
            log_ln!("Error Config: {:?}", config);
        }
    }

    (sta_stack, sta_runner)
}
