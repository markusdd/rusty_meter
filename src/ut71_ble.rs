//! UNI-T UT-D07A Bluetooth adapter. It forwards the meter's 2400 7o1 bytes
//! as BLE notifications, one or a few bytes at a time, with the parity bit
//! still set in bit 7.

use std::time::Duration;

use btleplug::api::{Central, CharPropFlags, Manager as _, Peripheral as _, ScanFilter};
use btleplug::platform::Manager;
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::multimeter::MeterMode;
use crate::ut71x;

const SERVICE_UUID: Uuid = Uuid::from_u128(0x49535343_fe7d_4ae5_8fa9_9fafd205e455);
const NOTIFY_UUID: Uuid = Uuid::from_u128(0x49535343_1e4d_4bd9_ba61_23c647249616);
/// Bluetooth SIG company id for Microchip, the chip behind the UT-D07A UART service.
const MICROCHIP_COMPANY_ID: u16 = 0x00cd;
const PROBE_LIMIT: usize = 5;

/// Devices from one scan. `matched` means the list is only UT-D07A adapters.
pub(crate) struct Ut71Scan {
    pub(crate) devices: Vec<(String, String)>,
    pub(crate) matched: bool,
}

struct SeenDevice {
    likely: bool,
    id: String,
    name: String,
    peripheral: btleplug::platform::Peripheral,
}

pub async fn scan() -> Result<Ut71Scan, String> {
    let adapter = first_adapter().await?;
    ensure_powered(&adapter).await?;
    // Do not filter the scan by the UART service. The UT-D07A often advertises
    // only a local name, and macOS hides the MAC address, so a service filter
    // returns an empty list.
    start_scan(&adapter).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let peripherals = adapter
        .peripherals()
        .await
        .map_err(|err| explain_bluetooth_error(err.to_string()))?;
    let mut found = Vec::new();
    for peripheral in peripherals {
        let id = peripheral.id().to_string();
        let props = peripheral
            .properties()
            .await
            .map_err(|err| explain_bluetooth_error(err.to_string()))?
            .unwrap_or_default();
        let name = props.local_name.unwrap_or_default();
        let likely = props.services.contains(&SERVICE_UUID)
            || props.manufacturer_data.contains_key(&MICROCHIP_COMPANY_ID)
            || name_looks_like_adapter(&name);
        found.push(SeenDevice {
            likely,
            id,
            name,
            peripheral,
        });
    }
    let _ = adapter.stop_scan().await;
    // The UART service is often missing from the advertisement. Connect briefly
    // to unnamed or generic modules and keep the ones that expose it.
    if !found.iter().any(|device| device.likely) {
        let mut probed = 0;
        for device in &mut found {
            if probed >= PROBE_LIMIT {
                break;
            }
            if !should_probe(&device.name) {
                continue;
            }
            probed += 1;
            if probe_is_ut71(&device.peripheral).await {
                device.likely = true;
            }
        }
    }
    let matched = found.iter().any(|device| device.likely);
    let mut found: Vec<(bool, String, String)> = found
        .into_iter()
        .filter(|device| !matched || device.likely)
        .map(|device| {
            (
                device.likely,
                device.id.clone(),
                label_for(&device.name, &device.id, device.likely),
            )
        })
        .collect();
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.2.to_ascii_lowercase().cmp(&b.2.to_ascii_lowercase()))
    });
    found.dedup_by(|a, b| a.1.eq_ignore_ascii_case(&b.1));
    if found.is_empty() {
        return Err(no_devices_message());
    }
    Ok(Ut71Scan {
        devices: found
            .into_iter()
            .map(|(_, id, label)| (id, label))
            .collect(),
        matched,
    })
}

pub async fn run(
    address: String,
    tx_value: mpsc::Sender<Option<f64>>,
    tx_mode: mpsc::Sender<(MeterMode, String)>,
    mut shutdown: oneshot::Receiver<()>,
    debug: bool,
) -> Result<(), String> {
    let adapter = first_adapter().await?;
    ensure_powered(&adapter).await?;
    start_scan(&adapter).await?;
    let peripheral = find_peripheral(&adapter, &address).await?;
    let _ = adapter.stop_scan().await;
    peripheral.connect().await.map_err(|err| err.to_string())?;
    peripheral
        .discover_services()
        .await
        .map_err(|err| err.to_string())?;
    let characteristic = notify_characteristic(&peripheral)?;
    peripheral
        .subscribe(&characteristic)
        .await
        .map_err(|err| err.to_string())?;
    let mut notes = peripheral
        .notifications()
        .await
        .map_err(|err| err.to_string())?;
    let mut packet_buf = Vec::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            note = notes.next() => {
                let Some(note) = note else { break };
                if note.uuid != characteristic.uuid {
                    continue;
                }
                for reading in ut71x::feed_ble_bytes(&mut packet_buf, &note.value) {
                    if debug {
                        println!(
                            "UT71 BLE: {} {:?} {}",
                            reading.value, reading.mode, reading.unit
                        );
                    }
                    if tx_value.send(Some(reading.value)).await.is_err() {
                        break;
                    }
                    let _ = tx_mode.send((reading.mode, reading.unit)).await;
                }
            }
        }
    }
    let _ = peripheral.disconnect().await;
    Ok(())
}

async fn first_adapter() -> Result<btleplug::platform::Adapter, String> {
    let manager = Manager::new()
        .await
        .map_err(|err| explain_bluetooth_error(err.to_string()))?;
    let adapters = manager
        .adapters()
        .await
        .map_err(|err| explain_bluetooth_error(err.to_string()))?;
    adapters
        .into_iter()
        .next()
        .ok_or_else(|| explain_bluetooth_error("No Bluetooth adapter found".to_owned()))
}

async fn start_scan(adapter: &btleplug::platform::Adapter) -> Result<(), String> {
    if adapter.start_scan(ScanFilter::default()).await.is_ok() {
        return Ok(());
    }
    adapter
        .start_scan(ScanFilter {
            services: vec![SERVICE_UUID],
        })
        .await
        .map_err(|err| err.to_string())
}

async fn ensure_powered(adapter: &btleplug::platform::Adapter) -> Result<(), String> {
    use btleplug::api::CentralState;
    // Unknown covers "still starting" and the macOS permission prompt. Wait
    // instead of failing the scan before the user can click Allow.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        match adapter
            .adapter_state()
            .await
            .map_err(|err| explain_bluetooth_error(err.to_string()))?
        {
            CentralState::PoweredOn => return Ok(()),
            CentralState::PoweredOff => return Err("Bluetooth is turned off.".into()),
            CentralState::Unknown => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(
                        "Bluetooth is not ready. Allow Rusty Meter to use Bluetooth, then scan again."
                            .into(),
                    );
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
}

async fn probe_is_ut71(peripheral: &btleplug::platform::Peripheral) -> bool {
    let connected = tokio::time::timeout(Duration::from_secs(3), peripheral.connect()).await;
    let ok = match connected {
        Ok(Ok(())) => {
            let _ = peripheral.discover_services().await;
            notify_characteristic(peripheral).is_ok()
        }
        _ => false,
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), peripheral.disconnect()).await;
    ok
}

async fn find_peripheral(
    adapter: &btleplug::platform::Adapter,
    id: &str,
) -> Result<btleplug::platform::Peripheral, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        for peripheral in adapter.peripherals().await.map_err(|err| err.to_string())? {
            if peripheral.id().to_string() == id {
                return Ok(peripheral);
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("Could not find the Bluetooth device {id}"))
}

fn notify_characteristic(
    peripheral: &btleplug::platform::Peripheral,
) -> Result<btleplug::api::Characteristic, String> {
    let characteristics = peripheral.characteristics();
    if let Some(chr) = characteristics.iter().find(|chr| chr.uuid == NOTIFY_UUID) {
        return Ok(chr.clone());
    }
    if let Some(chr) = characteristics.iter().find(|chr| {
        chr.service_uuid == SERVICE_UUID && chr.properties.contains(CharPropFlags::NOTIFY)
    }) {
        return Ok(chr.clone());
    }
    if let Some(chr) = characteristics
        .iter()
        .find(|chr| chr.properties.contains(CharPropFlags::NOTIFY))
    {
        return Ok(chr.clone());
    }
    let services: Vec<String> = peripheral
        .services()
        .iter()
        .map(|service| service.uuid.to_string())
        .collect();
    Err(format!(
        "No notify characteristic. Services seen: {}",
        if services.is_empty() {
            "none".to_owned()
        } else {
            services.join(", ")
        }
    ))
}

fn name_looks_like_adapter(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("D07")
        || upper.contains("UT71")
        || upper.contains("UNI-T")
        || upper.contains("UNI_T")
        || upper.contains("RN487")
        || upper.contains("BM70")
        || upper.contains("BM71")
        || upper.contains("ISSC")
}

fn label_for(name: &str, id: &str, likely: bool) -> String {
    let unnamed = name.is_empty() || name.eq_ignore_ascii_case(id);
    if likely && (unnamed || !name_looks_like_adapter(name)) {
        if unnamed {
            "UT-D07A".to_owned()
        } else {
            format!("{name} (UT-D07A)")
        }
    } else if name.is_empty() {
        id.to_owned()
    } else {
        name.to_owned()
    }
}

fn should_probe(name: &str) -> bool {
    if name_looks_like_adapter(name) || looks_like_personal_device(name) {
        return false;
    }
    if name.is_empty() {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    upper.contains("BLE")
        || upper.contains("SERIAL")
        || upper.contains("UART")
        || upper.contains("DMM")
        || name
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() || ch == '-' || ch == ':')
}

fn looks_like_personal_device(name: &str) -> bool {
    const SKIP: &[&str] = &[
        "AIRPOD",
        "IPHONE",
        "IPAD",
        "MACBOOK",
        "IMAC",
        "APPLE",
        "WATCH",
        "BEATS",
        "HEADPHONE",
        "KEYBOARD",
        "MOUSE",
        "TRACKPAD",
        "MAGIC",
        "CONTINUITY",
        "GALAXY",
        "PIXEL",
        "BUDS",
        "BOSE",
        "SONY",
        "JBL",
        "LOGITECH",
    ];
    let upper = name.to_ascii_uppercase();
    SKIP.iter().any(|needle| upper.contains(needle))
}

fn no_devices_message() -> String {
    let base = "Bluetooth scan saw no devices. Turn the UT-D07A on, put the meter in SEND, and scan again.";
    #[cfg(target_os = "macos")]
    {
        format!(
            "{base} On macOS, allow Rusty Meter (or the terminal that launched it) to use Bluetooth."
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        base.to_owned()
    }
}

fn explain_bluetooth_error(err: String) -> String {
    if err.to_ascii_lowercase().contains("permission") {
        format!("{err}. Allow Rusty Meter to use Bluetooth in System Settings, then scan again.")
    } else {
        err
    }
}

#[cfg(test)]
mod tests {
    use super::{label_for, looks_like_personal_device, name_looks_like_adapter, should_probe};

    #[test]
    fn adapter_names_match() {
        assert!(name_looks_like_adapter("UT-D07A"));
        assert!(name_looks_like_adapter("uni-t meter"));
        assert!(!name_looks_like_adapter("AirPods Pro"));
    }

    #[test]
    fn probe_skips_phones_and_known_adapters() {
        assert!(should_probe(""));
        assert!(should_probe("BLE-UART"));
        assert!(!should_probe("UT-D07A"));
        assert!(!should_probe("Michael's AirPods"));
        assert!(looks_like_personal_device("Magic Keyboard"));
    }

    #[test]
    fn likely_device_is_labeled_as_the_adapter() {
        assert_eq!(label_for("", "abc", true), "UT-D07A");
        assert_eq!(label_for("UT-D07A", "abc", true), "UT-D07A");
        assert_eq!(label_for("Desk", "abc", false), "Desk");
    }
}
