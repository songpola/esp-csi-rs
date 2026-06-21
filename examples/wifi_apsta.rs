#![no_std]
#![no_main]

//! AP + Station (APSTA) coexistence CSI example.
//!
//! The node joins an upstream AP as a station **and** runs a soft-AP that a
//! peer ESP32 associates to. CSI is captured from received frames; because the
//! CSI callback is global (it fires for the upstream AP *and* the peer *and*
//! any overheard traffic on the channel), this example shows the intended
//! pattern: **filter by source MAC (`CSIDataPacket.mac`) in your own callback**.
//!
//! Notes / gotchas (see the `esp_csi_rs::central::apsta` docs):
//! - Single radio → one channel: the soft-AP follows the station's channel, so
//!   set `PEER_MAC` to a peer that joins this soft-AP and make sure the peer
//!   uses the upstream AP's channel. Any channel on the `AccessPointConfig` is
//!   ignored.
//! - The peer must actually transmit (e.g. periodic pings/UDP) for its frames
//!   to produce CSI.

use crate::alloc::string::ToString;
use embassy_executor::Spawner;
use embassy_futures::join::join;
use embassy_time::{with_timeout, Duration, Timer};
use portable_atomic::{AtomicI32, AtomicU32, Ordering};

use esp_csi_rs::csi::CSIDataPacket;
use esp_csi_rs::logging::logging::{init_logger, LogMode};
use esp_csi_rs::{config::CsiConfig, CSINode, CollectionMode};
use esp_csi_rs::{
    get_dropped_packets_rx, get_pps_rx, get_pps_tx, get_rx_rate_hz, get_tx_rate_hz, log_ln,
    set_csi_callback, CSINodeClient, CSINodeHardware, WifiApStationConfig,
};
use esp_hal::clock::CpuClock;
use esp_hal::timer::timg::TimerGroup;
use esp_radio::wifi::ap::AccessPointConfig;
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{AuthenticationMethod, WifiController};
use {esp_backtrace as _, esp_println as _};

extern crate alloc;

static WIFI_CONTROLLER: static_cell::StaticCell<WifiController<'static>> =
    static_cell::StaticCell::new();

esp_bootloader_esp_idf::esp_app_desc!();

/// The peer ESP32's **station** MAC (the device that associates to our soft-AP).
/// Replace with your peer's MAC — CSI from any other source is ignored below.
const PEER_MAC: [u8; 6] = [0x00, 0x00, 0x00, 0x00, 0x00, 0x00];

// Shared state written by the inline CSI callback and read by `stats_task`.
static LATEST_PEER_RSSI: AtomicI32 = AtomicI32::new(0);
// CSI reports whose source MAC matched `PEER_MAC` (the frames we care about).
static PEER_CSI_COUNT: AtomicU32 = AtomicU32::new(0);
// All CSI reports, regardless of source — illustrates how much traffic the
// global callback sees vs. how much actually comes from the peer.
static TOTAL_CSI_COUNT: AtomicU32 = AtomicU32::new(0);

// On-device CSI processing hook. Runs inline in the WiFi callback — keep it
// fast: no heap allocation, no locking, no blocking I/O. This is where the
// caller-side source filtering happens (the crate delivers CSI unfiltered).
fn on_csi(packet: &CSIDataPacket) {
    TOTAL_CSI_COUNT.fetch_add(1, Ordering::Relaxed);

    // Filter to the peer: only process CSI from frames the peer transmitted.
    if packet.mac == PEER_MAC {
        LATEST_PEER_RSSI.store(packet.rssi as i32, Ordering::Relaxed);
        PEER_CSI_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

async fn stats_task() {
    with_timeout(Duration::from_secs(30), async {
        loop {
            Timer::after_secs(1).await;
            log_ln!(
                "RX PPS(avg): {}, TX PPS(avg): {}, RX Rate(Hz): {}, TX Rate(Hz): {}, RX Dropped: {}, CSI total: {}, CSI from peer: {}, Peer RSSI: {}",
                get_pps_rx(),
                get_pps_tx(),
                get_rx_rate_hz(),
                get_tx_rate_hz(),
                get_dropped_packets_rx(),
                TOTAL_CSI_COUNT.load(Ordering::Relaxed),
                PEER_CSI_COUNT.load(Ordering::Relaxed),
                LATEST_PEER_RSSI.load(Ordering::Relaxed),
            )
        }
    })
    .await
    .unwrap_err();
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    init_logger(spawner, LogMode::ArrayList);

    // Keep reclaimed heap moderate so internal RAM remains available for
    // Wi-Fi/RTOS task stacks during STA scan/connect and soft-AP bring-up.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 61440);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_interrupt =
        esp_hal::interrupt::software::SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_interrupt.software_interrupt0);

    log_ln!("Embassy initialized!");
    log_ln!("Starting Wifi AP+STA (APSTA) Node");

    let config_radio = esp_radio::wifi::ControllerConfig::default();
    let (wifi_controller, mut interfaces) =
        esp_radio::wifi::new(peripherals.WIFI, config_radio)
            .expect("Failed to initialize Wi-Fi controller");

    let controller = WIFI_CONTROLLER.init(wifi_controller);

    // Station side: join the upstream AP.
    let client_config = StationConfig::default()
        .with_ssid("Connected Motion ")
        .with_password("automotion@123".to_string())
        .with_auth_method(AuthenticationMethod::Wpa2Personal);

    // AP side: the soft-AP the peer associates to. The channel is intentionally
    // not set here — in coexistence the AP follows the station's channel.
    let ap_config = AccessPointConfig::default()
        .with_ssid("esp-csi-peer-ap")
        .with_password("csi-peer-pass".to_string())
        .with_auth_method(AuthenticationMethod::Wpa2Personal)
        .with_max_connections(1);

    let apsta_config = WifiApStationConfig {
        client_config,
        ap_config,
    };

    // Create a CSI Client Instance to handle CSI data and control messages
    let node_handle = CSINodeClient::new();
    // Create a CSINodeHardware instance the CSINode uses to drive the Wi-Fi HW.
    let csi_hardware = CSINodeHardware::new(&mut interfaces, controller);
    let mut node = CSINode::new(
        esp_csi_rs::Node::Central(esp_csi_rs::CentralOpMode::WifiApStation(apsta_config)),
        CollectionMode::Collector,
        Some(CsiConfig::default()),
        Some(1000),
        csi_hardware,
    );
    #[cfg(feature = "esp32c6")]
    node.set_protocol(esp_radio::wifi::Protocol::AX);
    #[cfg(not(feature = "esp32c6"))]
    node.set_protocol(esp_radio::wifi::Protocol::N);

    // Register the on-device CSI processing hook. Runs inline in the WiFi
    // callback for every CSI packet (from any source) — see `on_csi`, which
    // filters to `PEER_MAC`. Registering also opens the publish gate.
    set_csi_callback(on_csi);

    // Drive stats for the configured timeout, then ask the node to stop so
    // `node.run()` can drain its STA tasks and the join completes.
    let driver = async {
        stats_task().await;
        node_handle.send_stop().await;
    };
    join(node.run(), driver).await;

    loop {
        log_ln!("APSTA run complete");
        Timer::after(Duration::from_secs(1)).await;
    }
}
