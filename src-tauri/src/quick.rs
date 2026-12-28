//! Quick tiles: power actions, VPN, batteries of connected devices, a sound
//! recorder, UV and air quality, and Home Assistant.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use windows::core::{HSTRING, PWSTR};

use crate::ai_usage::{agent, http_error, now_ms};

const NO_WINDOW: u32 = 0x0800_0000;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

// ---- Power --------------------------------------------------------------------

/// Lock, sleep, sign out, restart or shut down. The widget asks for a second
/// click before anything that closes apps. Without /f, Windows still lets apps
/// with unsaved work object.
#[tauri::command]
pub async fn power_action(action: String) -> Result<(), String> {
    blocking(move || {
        let shutdown = |args: &[&str]| {
            Command::new("shutdown.exe").args(args).creation_flags(NO_WINDOW).spawn().map(|_| ()).map_err(|e| e.to_string())
        };
        match action.as_str() {
            "lock" => unsafe { windows::Win32::System::Shutdown::LockWorkStation() }.map_err(|e| e.message()),
            "sleep" => {
                let ok = unsafe { windows::Win32::System::Power::SetSuspendState(false, false, false) };
                if ok { Ok(()) } else { Err("Windows wouldn't go to sleep.".into()) }
            }
            "signout" => shutdown(&["/l"]),
            "restart" => shutdown(&["/r", "/t", "0"]),
            "shutdown" => shutdown(&["/s", "/t", "0"]),
            other => Err(format!("unknown power action {other}")),
        }
    })
    .await
}

/// Open one of the Windows settings pages the widgets link to.
#[tauri::command]
pub fn open_windows_settings(page: String) -> Result<(), String> {
    const PAGES: &[&str] = &["network-vpn", "bluetooth", "privacy-microphone", "powersleep"];
    if !PAGES.contains(&page.as_str()) {
        return Err("unknown settings page".into());
    }
    Command::new("explorer.exe").arg(format!("ms-settings:{page}")).spawn().map(|_| ()).map_err(|e| e.to_string())
}

// ---- VPN ------------------------------------------------------------------------

/// The names of VPN connections that are up. Windows' own VPNs appear as PPP
/// adapters; WireGuard, Tailscale and the like bring their own virtual adapter.
#[tauri::command]
pub async fn vpn_active() -> Result<Vec<String>, String> {
    blocking(|| Ok(active_vpns())).await
}

fn is_vpn_adapter(if_type: u32, description: &str) -> bool {
    const PPP: u32 = 23;
    const NAMES: &[&str] = &[
        "wireguard", "wintun", "tailscale", "openvpn", "tap-windows", "nordlynx", "nordvpn", "protonvpn", "expressvpn",
        "mullvad", "surfshark", "anyconnect", "cisco secure client", "fortinet", "forticlient", "pangp", "globalprotect",
        "zerotier", "cloudflare warp", "zscaler", "juniper", "pulse secure", "sonicwall",
    ];
    let d = description.to_lowercase();
    if_type == PPP || NAMES.iter().any(|n| d.contains(n))
}

fn active_vpns() -> Vec<String> {
    use windows::Win32::NetworkManagement::IpHelper::{GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH};
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_SKIP_MULTICAST;
    let mut size = 32 * 1024u32;
    let mut out = vec![];
    for _ in 0..3 {
        // u64s, so the structures inside are aligned.
        let mut buf = vec![0u64; size as usize / 8 + 1];
        let first = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        let r = unsafe { GetAdaptersAddresses(0, flags, None, Some(first), &mut size) };
        if r == 111 {
            continue; // buffer too small; `size` now says how much is needed
        }
        if r != 0 {
            break;
        }
        let mut p = first as *const IP_ADAPTER_ADDRESSES_LH;
        while let Some(a) = unsafe { p.as_ref() } {
            let text = |s: PWSTR| if s.is_null() { String::new() } else { unsafe { s.to_string() }.unwrap_or_default() };
            if a.OperStatus == IfOperStatusUp && is_vpn_adapter(a.IfType, &text(a.Description)) {
                out.push(text(a.FriendlyName));
            }
            p = a.Next;
        }
        break;
    }
    out
}

#[derive(Serialize)]
pub struct VpnProfile {
    name: String,
    server: String,
    connected: bool,
}

/// VPN connections set up in Windows.
#[tauri::command]
pub async fn vpn_profiles() -> Result<Vec<VpnProfile>, String> {
    blocking(profiles).await
}

fn profiles() -> Result<Vec<VpnProfile>, String> {
    let script = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; \
        $l=@(Get-VpnConnection -ErrorAction SilentlyContinue)+@(Get-VpnConnection -AllUserConnection -ErrorAction SilentlyContinue); \
        ConvertTo-Json -Compress @($l | Select-Object Name,ServerAddress,@{n='Up';e={$_.ConnectionStatus -eq 'Connected'}})";
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    Ok(v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some(VpnProfile {
                name: p["Name"].as_str()?.to_string(),
                server: p["ServerAddress"].as_str().unwrap_or("").to_string(),
                connected: p["Up"].as_bool().unwrap_or(false),
            })
        })
        .collect())
}

/// Connect or disconnect one of Windows' VPN connections, with the sign-in
/// Windows already has saved for it.
#[tauri::command]
pub async fn vpn_set(name: String, connect: bool) -> Result<(), String> {
    blocking(move || {
        if !profiles()?.iter().any(|p| p.name == name) {
            return Err("That VPN isn't set up in Windows any more.".into());
        }
        let mut cmd = Command::new("rasdial.exe");
        cmd.arg(&name).creation_flags(NO_WINDOW);
        if !connect {
            cmd.arg("/disconnect");
        }
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "Windows couldn't {} {name} (error {}). If it needs a password or a code, connect once from Windows' VPN settings.",
                if connect { "connect to" } else { "disconnect" },
                out.status.code().unwrap_or(0)
            ))
        }
    })
    .await
}

// ---- Batteries of connected devices --------------------------------------------------

#[derive(Serialize, Clone)]
pub struct DeviceBattery {
    name: String,
    percent: u8,
    connected: bool,
}

/// Bluetooth devices that report a battery level to Windows.
#[tauri::command]
pub async fn device_batteries() -> Result<Vec<DeviceBattery>, String> {
    blocking(|| batteries().map_err(|e| e.message())).await
}

fn batteries() -> windows::core::Result<Vec<DeviceBattery>> {
    use windows::core::Interface;
    use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationKind};
    use windows_collections::IIterable;
    use windows::Foundation::IPropertyValue;
    // DEVPKEY_Bluetooth_Battery and DEVPKEY_Device_IsConnected.
    const BATTERY: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";
    const CONNECTED: &str = "{83DA6326-97A6-4088-9453-A1923F573B29} 15";
    let props: IIterable<HSTRING> = vec![HSTRING::from(BATTERY), HSTRING::from(CONNECTED)].into();
    let bluetooth = HSTRING::from("System.Devices.ClassGuid:=\"{e0cbf06c-cd8b-4647-bb8a-263b43f0f974}\"");
    let found = DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(&bluetooth, &props, DeviceInformationKind::Device)?.get()?;
    let mut out: Vec<DeviceBattery> = vec![];
    for d in found {
        let p = d.Properties()?;
        let Some(percent) = p.Lookup(&HSTRING::from(BATTERY)).ok().and_then(|v| v.cast::<IPropertyValue>().ok()?.GetUInt8().ok()) else {
            continue;
        };
        let connected = p
            .Lookup(&HSTRING::from(CONNECTED))
            .ok()
            .and_then(|v| v.cast::<IPropertyValue>().ok()?.GetBoolean().ok())
            .unwrap_or(false);
        // Headsets list a hands-free entry of their own; keep one per device.
        let name = d.Name()?.to_string().replace(" Hands-Free AG", "").replace(" Hands-Free", "").trim().to_string();
        match out.iter_mut().find(|x| x.name == name) {
            Some(x) => {
                x.percent = x.percent.max(percent);
                x.connected |= connected;
            }
            None => out.push(DeviceBattery { name, percent: percent.min(100), connected }),
        }
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then(a.percent.cmp(&b.percent)));
    Ok(out)
}

// ---- Sound recorder --------------------------------------------------------------------

struct Recording {
    stop: mpsc::Sender<mpsc::Sender<Result<(), String>>>,
    started: u64,
    path: PathBuf,
}
static RECORDING: Mutex<Option<Recording>> = Mutex::new(None);

#[derive(Serialize)]
pub struct RecorderState {
    /// When the recording started (ms since 1970), or None when idle.
    started: Option<u64>,
}

fn recordings_dir() -> Result<PathBuf, String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Documents, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    let docs = unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Documents, KF_FLAG_DEFAULT, None).map_err(|e| e.message())?;
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    };
    Ok(PathBuf::from(docs).join("Sound Recordings"))
}

fn mci(command: &str) -> Result<(), String> {
    use windows::Win32::Media::Multimedia::{mciGetErrorStringW, mciSendStringW};
    let code = unsafe { mciSendStringW(&HSTRING::from(command), None, None) };
    if code == 0 {
        return Ok(());
    }
    let mut buf = [0u16; 256];
    unsafe {
        let _ = mciGetErrorStringW(code, &mut buf);
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(0);
    Err(String::from_utf16_lossy(&buf[..end]))
}

#[tauri::command]
pub fn recorder_state() -> RecorderState {
    RecorderState { started: RECORDING.lock().unwrap().as_ref().map(|r| r.started) }
}

/// Record the default microphone to Documents\Sound Recordings, on a thread of
/// its own (Windows ties a recording to the thread that opened it).
#[tauri::command]
pub async fn recorder_start() -> Result<(), String> {
    blocking(|| {
        let mut slot = RECORDING.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        let dir = recordings_dir()?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("Recording {}.wav", crate::screentime::stamp()));
        let (stop, stopped) = mpsc::channel::<mpsc::Sender<Result<(), String>>>();
        let (ready, is_ready) = mpsc::channel();
        let file = path.clone();
        std::thread::spawn(move || {
            let opened = mci("open new type waveaudio alias lumarec")
                .and_then(|_| mci("set lumarec bitspersample 16 channels 1 samplespersec 44100 bytespersec 88200 alignment 2"))
                .and_then(|_| mci("record lumarec"));
            let ok = opened.is_ok();
            let _ = ready.send(opened);
            if ok {
                if let Ok(reply) = stopped.recv() {
                    let saved = mci("stop lumarec").and_then(|_| mci(&format!("save lumarec \"{}\"", file.display())));
                    let _ = reply.send(saved);
                }
            }
            let _ = mci("close lumarec");
        });
        is_ready
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "The microphone didn't answer.".to_string())?
            .map_err(|e| format!("Couldn't record: {e}"))?;
        *slot = Some(Recording { stop, started: now_ms(), path });
        Ok(())
    })
    .await
}

/// Stop and save; returns the file's name.
#[tauri::command]
pub async fn recorder_stop() -> Result<String, String> {
    blocking(|| {
        let Some(r) = RECORDING.lock().unwrap().take() else { return Err("Nothing is being recorded.".into()) };
        let (reply, answer) = mpsc::channel();
        r.stop.send(reply).map_err(|_| "The recording ended early.".to_string())?;
        answer.recv_timeout(Duration::from_secs(30)).map_err(|_| "Saving took too long.".to_string())??;
        Ok(r.path.file_name().unwrap_or_default().to_string_lossy().into_owned())
    })
    .await
}

#[tauri::command]
pub fn recorder_folder() -> Result<(), String> {
    let dir = recordings_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Command::new("explorer.exe").arg(dir).spawn().map(|_| ()).map_err(|e| e.to_string())
}

// ---- UV and air quality ----------------------------------------------------------------

#[derive(Serialize)]
pub struct Air {
    uv: f64,
    uv_max: f64,
    /// US air quality index, 0-500.
    aqi: f64,
    pm25: f64,
    pm10: f64,
    ozone: f64,
    /// UV for each hour of today.
    uv_hours: Vec<f64>,
}

/// From Open-Meteo; only the chosen place's coordinates are sent.
#[tauri::command]
pub async fn air_quality(latitude: f64, longitude: f64) -> Result<Air, String> {
    blocking(move || {
        let v: Value = agent()
            .get("https://air-quality-api.open-meteo.com/v1/air-quality")
            .query("latitude", &format!("{latitude:.3}"))
            .query("longitude", &format!("{longitude:.3}"))
            .query("current", "us_aqi,pm2_5,pm10,ozone,uv_index")
            .query("hourly", "uv_index")
            .query("timezone", "auto")
            .query("forecast_days", "1")
            .call()
            .map_err(|e| http_error("Open-Meteo", e))?
            .into_json()
            .map_err(|e| format!("Open-Meteo sent data this build can't read ({e})."))?;
        let c = |k: &str| v["current"][k].as_f64().unwrap_or(0.0);
        let uv_hours: Vec<f64> = v["hourly"]["uv_index"].as_array().map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect()).unwrap_or_default();
        Ok(Air {
            uv: c("uv_index"),
            uv_max: uv_hours.iter().copied().fold(0.0, f64::max),
            aqi: c("us_aqi"),
            pm25: c("pm2_5"),
            pm10: c("pm10"),
            ozone: c("ozone"),
            uv_hours,
        })
    })
    .await
}

// ---- Home Assistant ----------------------------------------------------------------------

#[derive(Serialize)]
pub struct HomeEntity {
    id: String,
    name: String,
    kind: String,
    on: bool,
    available: bool,
}

/// The widget's saved address and token. Both come from this PC's own storage
/// by widget id, so a page can't have the token sent somewhere else.
fn home(id: &str) -> Result<(String, String), String> {
    let widget = crate::settings::get().widgets.into_iter().find(|w| w.id == id).ok_or("no such widget")?;
    let url = widget.config["url"].as_str().unwrap_or("").trim().trim_end_matches('/').to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("Add your Home Assistant address to start.".into());
    }
    let key = crate::secrets::load(id).ok_or("Add a key to start.")?;
    Ok((url, key))
}

fn home_kind(id: &str) -> Option<&str> {
    let kind = id.split('.').next()?;
    ["light", "switch", "fan", "scene", "input_boolean"].contains(&kind).then_some(kind)
}

fn home_entities(url: &str, key: &str) -> Result<Vec<HomeEntity>, String> {
    let v: Value = agent()
        .get(&format!("{url}/api/states"))
        .set("Authorization", &format!("Bearer {key}"))
        .call()
        .map_err(|e| http_error("Home Assistant", e))?
        .into_json()
        .map_err(|e| format!("Home Assistant sent data this build can't read ({e})."))?;
    let mut out: Vec<HomeEntity> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let id = e["entity_id"].as_str()?;
            let kind = home_kind(id)?;
            let state = e["state"].as_str().unwrap_or("");
            Some(HomeEntity {
                id: id.to_string(),
                name: e["attributes"]["friendly_name"].as_str().unwrap_or(id).to_string(),
                kind: kind.to_string(),
                on: state == "on",
                available: state != "unavailable",
            })
        })
        .collect();
    let rank = |k: &str| ["light", "switch", "fan", "input_boolean", "scene"].iter().position(|x| *x == k);
    out.sort_by(|a, b| rank(&a.kind).cmp(&rank(&b.kind)).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(out)
}

fn home_press(url: &str, key: &str, entity: &str) -> Result<(), String> {
    let kind = home_kind(entity).ok_or("this widget only controls lights, switches, fans and scenes")?;
    let service = if kind == "scene" { "scene/turn_on" } else { "homeassistant/toggle" };
    agent()
        .post(&format!("{url}/api/services/{service}"))
        .set("Authorization", &format!("Bearer {key}"))
        .send_json(json!({ "entity_id": entity }))
        .map(|_| ())
        .map_err(|e| http_error("Home Assistant", e))
}

#[tauri::command]
pub async fn home_states(id: String) -> Result<Vec<HomeEntity>, String> {
    blocking(move || {
        let (url, key) = home(&id)?;
        home_entities(&url, &key)
    })
    .await
}

/// Toggle a light, switch or fan, or turn a scene on.
#[tauri::command]
pub async fn home_toggle(id: String, entity: String) -> Result<(), String> {
    blocking(move || {
        let (url, key) = home(&id)?;
        home_press(&url, &key, &entity)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpn_adapters() {
        assert!(is_vpn_adapter(23, "Work"));
        assert!(is_vpn_adapter(53, "WireGuard Tunnel"));
        assert!(is_vpn_adapter(53, "Tailscale Tunnel"));
        assert!(!is_vpn_adapter(71, "Intel(R) Wi-Fi 6E AX211"));
        assert!(!is_vpn_adapter(6, "Hyper-V Virtual Ethernet Adapter"));
    }

    /// A stand-in Home Assistant: checks the request and answers like the real one.
    #[test]
    fn home_assistant_protocol() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let mut seen = vec![];
            for body in [
                r#"[{"entity_id":"scene.movie","state":"unknown","attributes":{"friendly_name":"Movie"}},{"entity_id":"light.desk","state":"on","attributes":{"friendly_name":"Desk"}},{"entity_id":"sensor.temp","state":"21","attributes":{}},{"entity_id":"switch.fan","state":"unavailable","attributes":{}}]"#,
                "[]",
            ] {
                let (mut s, _) = server.accept().unwrap();
                s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
                let (mut req, mut buf) = (String::new(), [0u8; 4096]);
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req += &String::from_utf8_lossy(&buf[..n]);
                }
                write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                seen.push(req);
            }
            seen
        });
        let e = home_entities(&url, "tok").unwrap();
        assert_eq!(e.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["light.desk", "switch.fan", "scene.movie"]);
        assert!(e[0].on && !e[1].available);
        home_press(&url, "tok", "light.desk").unwrap();
        assert!(home_press(&url, "tok", "lock.front_door").is_err());
        let seen = t.join().unwrap();
        assert!(seen[0].starts_with("GET /api/states") && seen[0].contains("Bearer tok"));
        assert!(seen[1].starts_with("POST /api/services/homeassistant/toggle") && seen[1].contains("light.desk"));
    }

    /// Reads this PC and a public weather service; changes nothing.
    #[test]
    #[ignore]
    fn live_read_only() {
        println!("vpn up: {:?}", active_vpns());
        println!("vpn profiles: {}", profiles().unwrap().len());
        match batteries() {
            Ok(b) => println!("batteries: {:?}", b.iter().map(|x| (x.percent, x.connected)).collect::<Vec<_>>()),
            Err(e) => println!("batteries failed: {e}"),
        }
        println!("recordings: {}", recordings_dir().unwrap().ends_with("Sound Recordings"));
        let a = tauri::async_runtime::block_on(air_quality(51.5, -0.12)).unwrap();
        println!("uv {} max {} aqi {} hours {}", a.uv, a.uv_max, a.aqi, a.uv_hours.len());
        assert_eq!(a.uv_hours.len(), 24);
    }
}
