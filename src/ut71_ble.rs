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

pub async fn scan() -> Result<Vec<(String, String)>, String> {
    let adapter = first_adapter().await?;
    ensure_powered(&adapter).await?;
    // Do not filter the scan by the UART service. The UT-D07A often advertises
    // only a local name, and macOS hides the MAC address, so a service filter
    // returns an empty list.
    start_scan(&adapter).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut found = Vec::new();
    for peripheral in adapter.peripherals().await.map_err(|err| err.to_string())? {
        let id = peripheral.id().to_string();
        let props = peripheral
            .properties()
            .await
            .map_err(|err| err.to_string())?
            .unwrap_or_default();
        let name = props.local_name.unwrap_or_default();
        let likely = props.services.contains(&SERVICE_UUID) || name_looks_like_adapter(&name);
        let label = if name.is_empty() { id.clone() } else { name };
        found.push((likely, id, label));
    }
    let _ = adapter.stop_scan().await;
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.2.to_ascii_lowercase().cmp(&b.2.to_ascii_lowercase()))
    });
    found.dedup_by(|a, b| a.1 == b.1);
    if found.is_empty() {
        return Err(
            "Bluetooth scan saw no devices. Turn the adapter on, put the meter in SEND, and scan again."
                .into(),
        );
    }
    Ok(found
        .into_iter()
        .map(|(_, id, label)| (id, label))
        .collect())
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
    let manager = Manager::new().await.map_err(|err| err.to_string())?;
    let adapters = manager.adapters().await.map_err(|err| err.to_string())?;
    adapters
        .into_iter()
        .next()
        .ok_or_else(|| "No Bluetooth adapter found".to_owned())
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
    match adapter
        .adapter_state()
        .await
        .map_err(|err| err.to_string())?
    {
        CentralState::PoweredOn => Ok(()),
        CentralState::PoweredOff => Err("Bluetooth is turned off.".into()),
        CentralState::Unknown => {
            Err("Bluetooth is not ready. Allow this app to use Bluetooth, then scan again.".into())
        }
    }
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
}
