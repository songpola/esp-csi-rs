#![no_std]
#![no_main]

//! APSTA *peer* example — the companion board to `wifi_apsta.rs`.
//!
//! This board associates to the APSTA node's **soft-AP** as a Wi-Fi station and
//! continuously emits broadcast trigger frames. Those frames are what the APSTA
//! node captures as CSI (tagged with this board's MAC). In the crate's role
//! model the peer is a *Central* — it generates traffic — running `WifiStation`
//! mode, not a Peripheral.
//!
//! Why [`WifiStationConfig::with_static_broadcast`]: the soft-AP has **no DHCP
//! server and no IP stack** (it is CSI-only). A normal station would block
//! forever waiting for a DHCP lease and never transmit. `StaticBroadcast` skips
//! DHCP, assigns a fixed address, and aims the trigger traffic at the subnet
//! broadcast — so frames reach the air with no DHCP, no gateway, and no
//! ARP/responder.
//!
//! Pairing notes:
//! - The SSID / password below must match the `ap_config` in `wifi_apsta.rs`.
//! - The peer lands on the soft-AP's channel automatically by associating, so
//!   it is always co-channel with the APSTA node (which has a single radio).
//! - Validate CSI capture on the **APSTA node** (board A): its `wifi_apsta`
//!   example counts "CSI from peer". This board's own stats only confirm that
//!   it is associated and hearing the AP (e.g. beacons).

use crate::alloc::string::ToString;
use embassy_executor::Spawner;
use embassy_futures::join::join;
use embassy_time::{with_timeout, Duration, Timer};
use portable_atomic::{AtomicI32, AtomicU32, Ordering};

use esp_csi_rs::csi::CSIDataPacket;
use esp_csi_rs::logging::logging::{init_logger, LogMode};
use esp_csi_rs::{config::CsiConfig, CSINode, CollectionMode};
use esp_csi_rs::{
    get_dropped_packets_rx, get_pps_rx, get_rx_rate_hz, log_ln, set_csi_callback, CSINodeClient,
    CSINodeHardware, WifiStationConfig,
};
use esp_hal::clock::CpuClock;
use esp_hal::timer::timg::TimerGroup;
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{AuthenticationMethod, WifiController};
use {esp_backtrace as _, esp_println as _};

extern crate alloc;

static WIFI_CONTROLLER: static_cell::StaticCell<WifiController<'static>> =
    static_cell::StaticCell::new();

esp_bootloader_esp_idf::esp_app_desc!();

// Shared state written by the inline CSI callback and read by `stats_task`.
// On the peer these reflect frames *received from the soft-AP* (beacons, etc.),
// which confirm the association is up. The peer's *transmitted* broadcast frames
// are what the APSTA node collects — validate that on board A, not here. (The
// crate only tallies TX stats on ESP-NOW paths, so TX PPS is intentionally not
// shown for a station node.)
static LATEST_RSSI: AtomicI32 = AtomicI32::new(0);
static CSI_PKT_COUNT: AtomicU32 = AtomicU32::new(0);

// On-device CSI processing hook. Runs inline in the WiFi callback — keep it
// fast: no heap allocation, no locking, no blocking I/O.
fn on_csi(packet: &CSIDataPacket) {
    LATEST_RSSI.store(packet.rssi as i32, Ordering::Relaxed);
    CSI_PKT_COUNT.fetch_add(1, Ordering::Relaxed);
}

async fn stats_task() {
    with_timeout(Duration::from_secs(30), async {
        loop {
            Timer::after_secs(1).await;
            log_ln!(
                "RX PPS(avg): {}, RX Rate(Hz): {}, RX Dropped: {}, CSI heard: {}, Latest RSSI: {}",
                get_pps_rx(),
                get_rx_rate_hz(),
                get_dropped_packets_rx(),
                CSI_PKT_COUNT.load(Ordering::Relaxed),
                LATEST_RSSI.load(Ordering::Relaxed),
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
    // Wi-Fi/RTOS task stacks during STA scan/connect.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 61440);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_interrupt =
        esp_hal::interrupt::software::SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_interrupt.software_interrupt0);

    log_ln!("Embassy initialized!");
    log_ln!("Starting APSTA Peer (Wi-Fi Station + broadcast trigger)");

    let config_radio = esp_radio::wifi::ControllerConfig::default();
    let (wifi_controller, mut interfaces) =
        esp_radio::wifi::new(peripherals.WIFI, config_radio)
            .expect("Failed to initialize Wi-Fi controller");

    let controller = WIFI_CONTROLLER.init(wifi_controller);

    // Station side: join the APSTA node's soft-AP. SSID/password/auth must match
    // the `ap_config` built in `wifi_apsta.rs`.
    let client_config = StationConfig::default()
        .with_ssid("esp-csi-peer-ap")
        .with_password("csi-peer-pass".to_string())
        .with_auth_method(AuthenticationMethod::Wpa2Personal);

    // `with_static_broadcast()` → no DHCP, fixed static IP, broadcast trigger
    // traffic. This is what makes the station usable as a peer against the
    // IP-less soft-AP (a plain DHCP station would stall and never transmit).
    let station_config = WifiStationConfig::new(client_config).with_static_broadcast();

    // Create a CSI Client Instance to handle CSI data and control messages
    let node_handle = CSINodeClient::new();
    // Create a CSINodeHardware instance the CSINode uses to drive the Wi-Fi HW.
    let csi_hardware = CSINodeHardware::new(&mut interfaces, controller);
    let mut node = CSINode::new(
        esp_csi_rs::Node::Central(esp_csi_rs::CentralOpMode::WifiStation(station_config)),
        CollectionMode::Collector,
        Some(CsiConfig::default()),
        // Trigger-traffic frequency: how fast the peer emits broadcast frames,
        // i.e. the rate at which the APSTA node can collect CSI from this board.
        Some(1000),
        csi_hardware,
    );
    #[cfg(feature = "esp32c6")]
    node.set_protocol(esp_radio::wifi::Protocol::AX);
    #[cfg(not(feature = "esp32c6"))]
    node.set_protocol(esp_radio::wifi::Protocol::N);

    // Register the on-device CSI hook (frames the peer hears from the AP).
    // Registering also opens the publish gate so the callback fires.
    set_csi_callback(on_csi);

    // Drive stats for the configured timeout, then ask the node to stop so
    // `node.run()` can drain its STA tasks and the join completes.
    let driver = async {
        stats_task().await;
        node_handle.send_stop().await;
    };
    join(node.run(), driver).await;

    loop {
        log_ln!("APSTA peer run complete");
        Timer::after(Duration::from_secs(1)).await;
    }
}
