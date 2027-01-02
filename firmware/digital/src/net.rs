#![allow(dead_code)]

use core::{
    fmt::Write as _,
    str::FromStr,
    sync::atomic::{AtomicBool, Ordering},
};

use alloc::{format, string::String};
use defmt::*;
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::{
    Config as NetConfig, DhcpConfig, Ipv4Address, Ipv4Cidr, Stack, StackResources, StaticConfigV4,
    tcp::TcpSocket,
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, mutex::Mutex};
use embassy_time::{Duration, Timer};
use esp_hal::{peripherals::WIFI, rng::Rng};
use esp_radio::{
    Controller as RadioController, init as radio_init,
    wifi::{self, AuthMethod, ClientConfig, ModeConfig, ScanMethod, WifiController, WifiDevice},
};
use heapless::{String as HString, Vec};
use static_cell::StaticCell;

use loadlynx_protocol::{
    CalKind, FAULT_MCU_OVER_TEMP, FAULT_OVERCURRENT, FAULT_OVERVOLTAGE, FAULT_SINK_OVER_TEMP,
    FastStatus, LimitProfile, LoadMode, PROTOCOL_VERSION, STATE_FLAG_CURRENT_LIMITED,
    STATE_FLAG_ENABLED, STATE_FLAG_LINK_GOOD, STATE_FLAG_POWER_LIMITED, STATE_FLAG_UV_LATCHED,
    SoftResetReason,
};

use crate::mdns::MdnsConfig;
use crate::{
    ANALOG_FW_VERSION_RAW, CalUartCommand, CalibrationMutex, ControlMutex, ENCODER_STEP_MA,
    ENCODER_VALUE, EepromMutex, FAST_STATUS_OK_COUNT, FW_VERSION, HELLO_SEEN, LAST_GOOD_FRAME_MS,
    LIMIT_PROFILE_DEFAULT, LINK_UP, LOAD_SWITCH_ENABLED, STATE_FLAG_REMOTE_ACTIVE, TARGET_I_MAX_MA,
    TARGET_I_MIN_MA, TelemetryMutex, WIFI_DNS, WIFI_GATEWAY, WIFI_HOSTNAME, WIFI_NETMASK, WIFI_PSK,
    WIFI_SSID, WIFI_STATIC_IP, bump_control_rev, control, eeprom, enqueue_cal_uart, mdns, now_ms32,
    timestamp_ms, ui::AnalogState,
};

use loadlynx_calibration_format::{self as calfmt, CalPoint, CurveKind, ProfileSource};

/// Allow only one active status SSE stream at a time to prevent exhausting the
/// small HTTP worker pool.
static STATUS_SSE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Shared Wi‑Fi/IPv4 state for future HTTP APIs.
#[derive(Clone, Copy, Debug)]
pub enum WifiConnectionState {
    Idle,
    Connecting,
    Connected,
    Error,
}

#[derive(Clone, Copy, Debug)]
pub enum WifiErrorKind {
    BadStaticConfig,
    ConnectFailed,
    ConnectTimeout,
    DhcpTimeout,
    LinkLost,
}

#[derive(Clone, Copy, Debug)]
pub struct WifiState {
    pub state: WifiConnectionState,
    pub ipv4: Option<Ipv4Address>,
    pub gateway: Option<Ipv4Address>,
    pub is_static: bool,
    pub last_error: Option<WifiErrorKind>,
    pub mac: Option<[u8; 6]>,
    pub reconfigure_requested: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WifiCredentialSource {
    Factory,
    User,
    None,
}

struct WifiCredentials {
    ssid: Option<String>,
    psk: Option<String>,
    source: WifiCredentialSource,
}

impl WifiState {
    const fn new() -> Self {
        Self {
            state: WifiConnectionState::Idle,
            ipv4: None,
            gateway: None,
            is_static: false,
            last_error: None,
            mac: None,
            reconfigure_requested: false,
        }
    }
}

#[derive(Clone)]
struct DeviceNames {
    mac: [u8; 6],
    mac_str: HString<17>,
    short_id: HString<6>,
    hostname: HString<32>,
    hostname_fqdn: HString<48>,
}

pub type WifiStateMutex = Mutex<CriticalSectionRawMutex, WifiState>;

static WIFI_STATE_CELL: StaticCell<WifiStateMutex> = StaticCell::new();
static RADIO_CONTROLLER: StaticCell<RadioController<'static>> = StaticCell::new();
// Allow a modest number of simultaneous TCP sockets (HTTP fetches + SSE).
// Value chosen to cover a typical browser's 4–6 parallel GETs without being
// wasteful on RAM.
static NET_RESOURCES: StaticCell<StackResources<10>> = StaticCell::new();

fn derive_device_names(mac: [u8; 6]) -> DeviceNames {
    let short_id = mdns::short_id_from_mac(mac);
    let hostname = mdns::hostname_from_short_id(short_id.as_str());
    let hostname_fqdn = mdns::fqdn_from_hostname(hostname.as_str());
    let mac_str = format_mac(mac);

    DeviceNames {
        mac,
        mac_str,
        short_id,
        hostname,
        hostname_fqdn,
    }
}

fn format_mac(mac: [u8; 6]) -> HString<17> {
    let mut s: HString<17> = HString::new();
    for (idx, byte) in mac.iter().enumerate() {
        let _ = core::write!(s, "{:02x}", byte);
        if idx != mac.len() - 1 {
            let _ = s.push(':');
        }
    }
    s
}

/// Initialize shared Wi‑Fi state storage.
pub fn init_wifi_state() -> &'static WifiStateMutex {
    WIFI_STATE_CELL.init(Mutex::new(WifiState::new()))
}

fn parse_ipv4(s: &str) -> Option<Ipv4Address> {
    let mut parts = [0u8; 4];
    let mut idx = 0;
    for part in s.split('.') {
        if idx >= 4 {
            return None;
        }
        let v = u8::from_str(part).ok()?;
        parts[idx] = v;
        idx += 1;
    }
    if idx != 4 {
        return None;
    }
    Some(Ipv4Address::new(parts[0], parts[1], parts[2], parts[3]))
}

fn netmask_to_prefix(mask: Ipv4Address) -> Option<u8> {
    let octets = mask.octets();
    let value = u32::from_be_bytes(octets);
    let ones = value.count_ones();
    if ones > 32 {
        return None;
    }
    let prefix = ones as u8;
    let reconstructed = if prefix == 0 {
        0
    } else {
        u32::MAX.checked_shl(32 - prefix as u32)?
    };
    if reconstructed == value {
        Some(prefix)
    } else {
        None
    }
}

fn build_net_config_from_env() -> (NetConfig, bool) {
    let static_ip = WIFI_STATIC_IP;
    let netmask = WIFI_NETMASK;
    let gateway = WIFI_GATEWAY;

    if let (Some(ip_s), Some(mask_s), Some(gw_s)) = (static_ip, netmask, gateway) {
        if let (Some(ip), Some(mask), Some(gw)) =
            (parse_ipv4(ip_s), parse_ipv4(mask_s), parse_ipv4(gw_s))
        {
            if let Some(prefix) = netmask_to_prefix(mask) {
                let cidr = Ipv4Cidr::new(ip, prefix);
                let mut dns_servers: Vec<Ipv4Address, 3> = Vec::new();

                if let Some(dns_s) = WIFI_DNS
                    && let Some(dns_ip) = parse_ipv4(dns_s)
                {
                    let _ = dns_servers.push(dns_ip);
                }

                let static_cfg = StaticConfigV4 {
                    address: cidr,
                    gateway: Some(gw),
                    dns_servers,
                };

                info!(
                    "Wi-Fi using static IPv4: addr={} prefix={} gw={}",
                    ip, prefix, gw
                );

                return (NetConfig::ipv4_static(static_cfg), true);
            } else {
                warn!(
                    "Wi-Fi static netmask invalid (mask={}); falling back to DHCP",
                    mask
                );
            }
        } else {
            warn!(
                "Wi-Fi static config parse failed (ip={:?}, netmask={:?}, gateway={:?}); falling back to DHCP",
                static_ip, netmask, gateway
            );
        }
    }

    let cfg = NetConfig::dhcpv4(DhcpConfig::default());
    info!("Wi-Fi using DHCPv4 for IPv4 configuration");
    (cfg, false)
}

pub fn spawn_wifi_and_http(
    spawner: &Spawner,
    wifi_peripheral: WIFI<'static>,
    wifi_state: &'static WifiStateMutex,
    telemetry: &'static TelemetryMutex,
    calibration: &'static CalibrationMutex,
    eeprom: &'static EepromMutex,
    control: &'static ControlMutex,
) {
    // Initialize the shared radio controller once. If the radio init fails, log
    // and gracefully skip Wi‑Fi/HTTP so the rest of the system can run.
    let radio = match radio_init() {
        Ok(ctrl) => ctrl,
        Err(err) => {
            warn!("Wi-Fi radio init failed; disabling Wi-Fi/HTTP: {:?}", err);
            return;
        }
    };
    let radio_ctrl = RADIO_CONTROLLER.init(radio);

    let (wifi_controller, wifi_interfaces) =
        match wifi::new(radio_ctrl, wifi_peripheral, Default::default()) {
            Ok(v) => v,
            Err(err) => {
                warn!(
                    "Wi-Fi driver init (wifi::new) failed; disabling Wi-Fi/HTTP: {:?}",
                    err
                );
                return;
            }
        };

    let wifi_device: WifiDevice<'static> = wifi_interfaces.sta;
    let wifi_mac = wifi_device.mac_address();
    let device_names = derive_device_names(wifi_mac);

    let (net_cfg, is_static) = build_net_config_from_env();

    let rng = Rng::new();
    let seed = (rng.random() as u64) << 32 | rng.random() as u64;

    let resources = NET_RESOURCES.init(StackResources::<10>::new());
    let (stack, runner) = embassy_net::new(wifi_device, net_cfg, resources, seed);

    info!("spawning Wi-Fi connection task");
    spawner
        .spawn(wifi_task(
            wifi_controller,
            stack,
            wifi_state,
            is_static,
            wifi_mac,
            eeprom,
        ))
        .expect("wifi_task spawn");

    info!("spawning HTTP workers (count={})", HTTP_WORKER_COUNT);
    for idx in 0..HTTP_WORKER_COUNT {
        spawner
            .spawn(http_worker(
                stack,
                wifi_state,
                telemetry,
                calibration,
                eeprom,
                control,
                idx,
            ))
            .expect("http_worker spawn");
    }

    let mdns_cfg = MdnsConfig {
        hostname: device_names.hostname.clone(),
        hostname_fqdn: device_names.hostname_fqdn.clone(),
        port: HTTP_PORT,
    };
    info!(
        "spawning mDNS task (hostname={}, short_id={})",
        device_names.hostname_fqdn.as_str(),
        device_names.short_id.as_str(),
    );
    spawner
        .spawn(mdns::mdns_task(stack, mdns_cfg))
        .expect("mdns_task spawn");

    info!("spawning network stack runner");
    spawner
        .spawn(net_task(runner))
        .expect("net_task runner spawn");
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, WifiDevice<'static>>) {
    runner.run().await;
}

#[embassy_executor::task]
async fn wifi_task(
    mut controller: WifiController<'static>,
    stack: Stack<'static>,
    state: &'static WifiStateMutex,
    is_static_ip: bool,
    mac: [u8; 6],
    eeprom: &'static EepromMutex,
) {
    info!(
        "Wi-Fi task starting (ssid=\"{}\", hostname={:?}, static_ip={})",
        WIFI_SSID, WIFI_HOSTNAME, is_static_ip,
    );

    loop {
        let credentials = read_wifi_credentials(eeprom).await;
        let source = match credentials.source {
            WifiCredentialSource::Factory => "factory",
            WifiCredentialSource::User => "user",
            WifiCredentialSource::None => "none",
        };
        let Some(ssid) = credentials.ssid.clone() else {
            info!("Wi-Fi credentials unavailable (source=none); waiting for EEPROM/user config");
            if matches!(controller.is_started(), Ok(true)) {
                let _ = controller.disconnect_async().await;
                if let Err(err) = controller.stop_async().await {
                    warn!(
                        "Wi-Fi stop_async after credentials cleared error: {:?}",
                        err
                    );
                }
            }
            {
                let mut guard = state.lock().await;
                guard.state = WifiConnectionState::Idle;
                guard.ipv4 = None;
                guard.gateway = None;
                guard.last_error = None;
            }
            Timer::after(Duration::from_secs(2)).await;
            continue;
        };
        let Some(psk) = credentials.psk.clone() else {
            warn!("Wi-Fi credentials missing PSK for source={}", source);
            if matches!(controller.is_started(), Ok(true)) {
                let _ = controller.disconnect_async().await;
                if let Err(err) = controller.stop_async().await {
                    warn!("Wi-Fi stop_async after missing PSK error: {:?}", err);
                }
            }
            {
                let mut guard = state.lock().await;
                guard.state = WifiConnectionState::Idle;
                guard.ipv4 = None;
                guard.gateway = None;
                guard.last_error = Some(WifiErrorKind::ConnectFailed);
            }
            Timer::after(Duration::from_secs(2)).await;
            continue;
        };
        {
            let mut guard = state.lock().await;
            guard.state = WifiConnectionState::Connecting;
            guard.ipv4 = None;
            guard.gateway = None;
            guard.last_error = None;
            guard.reconfigure_requested = false;
        }

        let client_config = ModeConfig::Client(
            ClientConfig::default()
                .with_ssid(ssid.clone())
                .with_password(psk.clone())
                .with_auth_method(AuthMethod::WpaWpa2Personal)
                .with_scan_method(ScanMethod::AllChannels)
                .with_failure_retry_cnt(3),
        );

        if matches!(controller.is_started(), Ok(true)) {
            let _ = controller.disconnect_async().await;
            if let Err(err) = controller.stop_async().await {
                warn!("Wi-Fi stop_async before reconfigure error: {:?}", err);
            }
        }

        if let Err(err) = controller.set_config(&client_config) {
            warn!("Wi-Fi set_config error: {:?}", err);
            {
                let mut guard = state.lock().await;
                guard.state = WifiConnectionState::Error;
                guard.last_error = Some(WifiErrorKind::ConnectFailed);
            }
            Timer::after(Duration::from_secs(10)).await;
            continue;
        }

        info!("Starting Wi-Fi STA");
        if let Err(err) = controller.start_async().await {
            warn!("Wi-Fi start_async error: {:?}", err);
            {
                let mut guard = state.lock().await;
                guard.state = WifiConnectionState::Error;
                guard.last_error = Some(WifiErrorKind::ConnectFailed);
            }
            Timer::after(Duration::from_secs(10)).await;
            continue;
        }

        info!(
            "Connecting to Wi-Fi SSID=\"{}\" (source={})",
            ssid.as_str(),
            source
        );
        const WIFI_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
        let connect_result = select(
            controller.connect_async(),
            Timer::after(WIFI_CONNECT_TIMEOUT),
        )
        .await;
        match connect_result {
            Either::First(Ok(())) => {
                info!("Wi-Fi connect_async returned Ok; waiting for IPv4 config");

                let mut retries: u8 = 0;
                loop {
                    if stack.is_config_up() {
                        break;
                    }
                    if retries >= 30 {
                        warn!("Wi-Fi DHCP/static config not ready within timeout");
                        {
                            let mut guard = state.lock().await;
                            guard.state = WifiConnectionState::Error;
                            guard.last_error = Some(WifiErrorKind::DhcpTimeout);
                        }
                        break;
                    }
                    retries = retries.saturating_add(1);
                    Timer::after(Duration::from_millis(500)).await;
                }

                if !stack.is_config_up() {
                    Timer::after(Duration::from_secs(5)).await;
                    continue;
                }

                if let Some(cfg) = stack.config_v4() {
                    let ip = cfg.address.address();
                    let gw = cfg.gateway.unwrap_or(Ipv4Address::UNSPECIFIED);
                    info!("Wi-Fi link up: ip={} gw={}", ip, gw);
                    {
                        let mut guard = state.lock().await;
                        guard.state = WifiConnectionState::Connected;
                        guard.ipv4 = Some(ip);
                        guard.gateway = Some(gw);
                        guard.is_static = is_static_ip;
                        guard.last_error = None;
                        guard.mac = Some(mac);
                    }
                }

                loop {
                    Timer::after(Duration::from_secs(2)).await;
                    if !matches!(controller.is_connected(), Ok(true)) {
                        warn!("Wi-Fi STA disconnected; will retry");
                        {
                            let mut guard = state.lock().await;
                            guard.state = WifiConnectionState::Error;
                            guard.last_error = Some(WifiErrorKind::LinkLost);
                        }
                        break;
                    }

                    let next = read_wifi_credentials(eeprom).await;
                    let reconfigure_requested = { state.lock().await.reconfigure_requested };
                    if reconfigure_requested
                        || next.source != credentials.source
                        || next.ssid != Some(ssid.clone())
                        || next.psk != Some(psk.clone())
                    {
                        info!("Wi-Fi credentials changed; reconnecting");
                        let _ = controller.disconnect_async().await;
                        break;
                    }
                }
            }
            Either::First(Err(err)) => {
                warn!("Wi-Fi connect_async error: {:?}", err);
                {
                    let mut guard = state.lock().await;
                    guard.state = WifiConnectionState::Error;
                    guard.last_error = Some(WifiErrorKind::ConnectFailed);
                }
                Timer::after(Duration::from_secs(10)).await;
            }
            Either::Second(_) => {
                warn!("Wi-Fi connect_async timed out; stopping STA before retry");
                {
                    let mut guard = state.lock().await;
                    guard.state = WifiConnectionState::Error;
                    guard.ipv4 = None;
                    guard.gateway = None;
                    guard.last_error = Some(WifiErrorKind::ConnectTimeout);
                }
                let _ = controller.disconnect_async().await;
                if let Err(err) = controller.stop_async().await {
                    warn!("Wi-Fi stop_async after connect timeout error: {:?}", err);
                }
                Timer::after(Duration::from_secs(5)).await;
            }
        }

        // Small cooperative delay between retries.
        Timer::after(Duration::from_millis(100)).await;
    }
}

async fn read_wifi_credentials(eeprom: &'static EepromMutex) -> WifiCredentials {
    let user = {
        let mut guard = eeprom.lock().await;
        guard.read_wifi_blob().await.ok().and_then(|blob| {
            eeprom::decode_wifi_blob(&blob)
                .map(|parts| (String::from(parts.ssid), String::from(parts.psk)))
        })
    };

    if let Some((ssid, psk)) = user {
        WifiCredentials {
            ssid: Some(ssid),
            psk: Some(psk),
            source: WifiCredentialSource::User,
        }
    } else if let (Some(ssid), Some(psk)) = (WIFI_SSID, WIFI_PSK) {
        WifiCredentials {
            ssid: Some(String::from(ssid)),
            psk: Some(String::from(psk)),
            source: WifiCredentialSource::Factory,
        }
    } else {
        WifiCredentials {
            ssid: None,
            psk: None,
            source: WifiCredentialSource::None,
        }
    }
}

// Keep at least one worker in accept() even if another is occupied by SSE, avoiding
// browser-side ECONNREFUSED while reusing the same HTTP port and stack.
//
// Browsers often issue 4+ parallel HTTP requests on page load (identity, status,
// cc, calibration mode, etc.). Keep enough workers to absorb that burst.
const HTTP_WORKER_COUNT: usize = 4;
const HTTP_PORT: u16 = 80;

#[embassy_executor::task(pool_size = HTTP_WORKER_COUNT)]
async fn http_worker(
    stack: Stack<'static>,
    state: &'static WifiStateMutex,
    telemetry: &'static TelemetryMutex,
    calibration: &'static CalibrationMutex,
    eeprom: &'static EepromMutex,
    control: &'static ControlMutex,
    worker_id: usize,
) {
    let mut rx_buf = [0u8; 1024];
    let mut tx_buf = [0u8; 1024];

    info!("HTTP worker {} starting (port={})", worker_id, HTTP_PORT);

    loop {
        // Ensure network is configured before accepting connections.
        stack.wait_config_up().await;

        let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
        socket.set_timeout(Some(Duration::from_secs(10)));

        match socket.accept(HTTP_PORT).await {
            Ok(()) => {
                if let Err(err) = handle_http_connection(
                    &mut socket,
                    state,
                    telemetry,
                    calibration,
                    eeprom,
                    control,
                )
                .await
                {
                    warn!(
                        "HTTP worker {} connection handling error: {:?}",
                        worker_id, err
                    );
                }
                // Close the connection gracefully (FIN) instead of aborting it
                // with a TCP RST. Browsers may treat RST as a network error even
                // after receiving a complete HTTP response.
                socket.close();
                let _ = socket.flush().await;
            }
            Err(err) => {
                warn!("HTTP worker {} accept error: {:?}", worker_id, err);
                Timer::after(Duration::from_millis(200)).await;
            }
        }
    }
}

async fn handle_http_connection(
    socket: &mut TcpSocket<'_>,
    wifi_state: &'static WifiStateMutex,
    telemetry: &'static TelemetryMutex,
    calibration: &'static CalibrationMutex,
    eeprom: &'static EepromMutex,
    control: &'static ControlMutex,
) -> Result<(), embassy_net::tcp::Error> {
    // The firmware HTTP parser is intentionally simple. Keep a bounded request
    // body buffer, but avoid requiring "headers + body" to fit at the same time
    // by discarding headers after parsing them.
    //
    // Keep this small because it becomes part of the async task's state for
    // each HTTP worker. Calibration requests use a compact points encoding so
    // 1 KiB is sufficient for the maximum 24-point payload.
    const MAX_REQUEST_SIZE: usize = 1024;

    let mut buf = [0u8; MAX_REQUEST_SIZE];
    let mut total = 0usize;

    // Read until we see the end of headers or the buffer is full.
    loop {
        let n = socket.read(&mut buf[total..]).await?;
        if n == 0 {
            // Connection closed before any data.
            if total == 0 {
                return Ok(());
            }
            break;
        }
        total += n;
        if total >= MAX_REQUEST_SIZE {
            break;
        }
        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }

    if total == 0 {
        return Ok(());
    }

    // Parse the request line and headers. To avoid borrowing conflicts with
    // subsequent reads, copy the small method/path/version tokens into owned
    // Strings and only keep indices for the header/body split points.
    let (
        method_s,
        path_s,
        version_s,
        header_end,
        content_length,
        has_content_length,
        origin_s,
        accept_event_stream,
    ) = {
        // Try to parse as UTF‑8; fall back to an error on failure.
        let req_str = match core::str::from_utf8(&buf[..total]) {
            Ok(s) => s,
            Err(_) => {
                let mut body = String::new();
                write_error_body(
                    &mut body,
                    "INVALID_REQUEST",
                    "request is not valid UTF-8",
                    false,
                    None,
                );
                write_http_response(socket, "HTTP/1.1", "400 Bad Request", &body, None).await?;
                return Ok(());
            }
        };

        let mut content_length = 0usize;
        let mut has_content_length = false;
        let mut origin_s: Option<String> = None;
        let mut accept_event_stream = false;

        let mut lines = req_str.lines();
        let request_line = lines.next().unwrap_or("");

        let mut parts = request_line.split_whitespace();
        let method_s = String::from(parts.next().unwrap_or(""));
        let path_s = String::from(parts.next().unwrap_or(""));
        let version_s = String::from(parts.next().unwrap_or("HTTP/1.1"));

        // Locate the end of headers and the beginning of the (optional) body.
        let header_end = match req_str.find("\r\n\r\n") {
            Some(idx) => idx + 4,
            None => {
                let mut body = String::new();
                write_error_body(
                    &mut body,
                    "INVALID_REQUEST",
                    "malformed HTTP headers",
                    false,
                    None,
                );
                write_http_response(socket, "HTTP/1.1", "400 Bad Request", &body, None).await?;
                return Ok(());
            }
        };

        // Parse headers we care about.
        for line in req_str[..header_end].lines().skip(1) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("content-length:") {
                if let Ok(len) = rest.trim().parse::<usize>() {
                    content_length = len;
                    has_content_length = true;
                }
            } else if lower.starts_with("origin:") {
                // Echo Origin when present. This improves compatibility with
                // browser preflight checks (including Private Network Access).
                let rest = line.split_once(':').map(|x| x.1).unwrap_or("").trim();
                if !rest.is_empty() {
                    origin_s = Some(String::from(rest));
                }
            } else if let Some(rest) = lower.strip_prefix("accept:")
                && rest.contains("text/event-stream")
            {
                accept_event_stream = true;
            }
        }

        (
            method_s,
            path_s,
            version_s,
            header_end,
            content_length,
            has_content_length,
            origin_s,
            accept_event_stream,
        )
    };

    let method = method_s.as_str();
    let path = path_s.as_str();
    let version = version_s.as_str();
    let cors_origin = origin_s.as_deref();

    // Only HTTP/1.1 is supported.
    if version != "HTTP/1.1" {
        let mut body = String::new();
        write_error_body(
            &mut body,
            "INVALID_REQUEST",
            "only HTTP/1.1 is supported",
            false,
            None,
        );
        write_http_response(socket, "HTTP/1.1", "400 Bad Request", &body, cors_origin).await?;
        return Ok(());
    }

    // Ensure the full body has been read for PUT/POST requests that carry a JSON payload.
    let mut body_str: &str = "";
    if method == "PUT" || method == "POST" {
        if !has_content_length {
            let mut body = String::new();
            write_error_body(
                &mut body,
                "INVALID_REQUEST",
                "missing Content-Length for PUT/POST request",
                false,
                None,
            );
            write_http_response(socket, "HTTP/1.1", "400 Bad Request", &body, cors_origin).await?;
            return Ok(());
        }

        if content_length > MAX_REQUEST_SIZE {
            let mut body = String::new();
            write_error_body(
                &mut body,
                "INVALID_REQUEST",
                "request body too large",
                false,
                None,
            );
            write_http_response(
                socket,
                "HTTP/1.1",
                "413 Payload Too Large",
                &body,
                cors_origin,
            )
            .await?;
            return Ok(());
        }

        // If we already read some body bytes alongside the header, slide them down
        // to the start of the buffer so we only need space for the body (not
        // header+body).
        let mut body_bytes = total.saturating_sub(header_end);
        if body_bytes > 0 {
            buf.copy_within(header_end..total, 0);
        }
        if body_bytes > content_length {
            body_bytes = content_length;
        }
        total = body_bytes;

        while total < content_length {
            let n = socket.read(&mut buf[total..content_length]).await?;
            if n == 0 {
                break;
            }
            total += n;
        }

        if total < content_length {
            let mut body = String::new();
            write_error_body(
                &mut body,
                "INVALID_REQUEST",
                "truncated HTTP request body",
                false,
                None,
            );
            write_http_response(socket, "HTTP/1.1", "400 Bad Request", &body, cors_origin).await?;
            return Ok(());
        }

        body_str = core::str::from_utf8(&buf[..content_length]).unwrap_or("");
    }

    let mut body = String::new();

    // Handle CORS preflight early for any API v1 endpoint. Browsers will send
    // an OPTIONS request when non-simple headers are used (e.g. JSON).
    if method == "OPTIONS" {
        if path.starts_with("/api/v1/") {
            // Empty body is fine; write_http_response already emits the
            // CORS headers we need. Use 200 to satisfy strict preflight
            // checks that expect an \"OK\" status.
            write_http_response(socket, version, "200 OK", "", cors_origin).await?;
            return Ok(());
        }

        write_error_body(
            &mut body,
            "INVALID_REQUEST",
            "unsupported OPTIONS path",
            false,
            None,
        );
        write_http_response(socket, version, "400 Bad Request", &body, cors_origin).await?;
        return Ok(());
    }

    match (method, path) {
        ("GET", "/api/v1/ping") | ("GET", "/health") => {
            body.push_str(r#"{"ok":true}"#);
            write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
        }
        ("GET", "/api/v1/identity") => {
            match render_identity_json(&mut body, wifi_state).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    // render_identity_json already encoded the appropriate ErrorResponse.
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("GET", "/api/v1/status") => {
            if accept_event_stream {
                return handle_status_sse(socket, telemetry, cors_origin).await;
            }
            match render_status_json(&mut body, telemetry).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("GET", "/api/v1/calibration/profile") => {
            match render_calibration_profile_json(&mut body, calibration).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("POST", "/api/v1/calibration/apply") => {
            match handle_calibration_apply(body_str, &mut body, calibration).await {
                Ok(kind) => {
                    // Immediate UART downlink (multi-chunk CalWrite) is queued onto the UART TX task.
                    if let Err(code) = enqueue_cal_uart(CalUartCommand::SendCurve(kind)) {
                        write_error_body(&mut body, "UNAVAILABLE", code, true, None);
                        write_http_response(
                            socket,
                            version,
                            "503 Service Unavailable",
                            &body,
                            cors_origin,
                        )
                        .await?;
                    } else {
                        write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                    }
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("POST", "/api/v1/calibration/commit") => {
            match handle_calibration_commit(body_str, &mut body, calibration, eeprom).await {
                Ok(kind) => {
                    if let Err(code) = enqueue_cal_uart(CalUartCommand::SendCurve(kind)) {
                        write_error_body(&mut body, "UNAVAILABLE", code, true, None);
                        write_http_response(
                            socket,
                            version,
                            "503 Service Unavailable",
                            &body,
                            cors_origin,
                        )
                        .await?;
                    } else {
                        write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                    }
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("POST", "/api/v1/calibration/reset") => {
            match handle_calibration_reset(body_str, &mut body, calibration, eeprom).await {
                Ok(Some(kind)) => {
                    if let Err(code) = enqueue_cal_uart(CalUartCommand::SendCurve(kind)) {
                        write_error_body(&mut body, "UNAVAILABLE", code, true, None);
                        write_http_response(
                            socket,
                            version,
                            "503 Service Unavailable",
                            &body,
                            cors_origin,
                        )
                        .await?;
                    } else {
                        write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                    }
                }
                Ok(None) => {
                    if let Err(code) = enqueue_cal_uart(CalUartCommand::SendAllCurves) {
                        write_error_body(&mut body, "UNAVAILABLE", code, true, None);
                        write_http_response(
                            socket,
                            version,
                            "503 Service Unavailable",
                            &body,
                            cors_origin,
                        )
                        .await?;
                    } else {
                        write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                    }
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("POST", "/api/v1/calibration/mode") => {
            match parse_calibration_mode_request(body_str, &mut body) {
                Ok(kind) => {
                    if let Err(code) = enqueue_cal_uart(CalUartCommand::SetMode(kind)) {
                        write_error_body(&mut body, "UNAVAILABLE", code, true, None);
                        write_http_response(
                            socket,
                            version,
                            "503 Service Unavailable",
                            &body,
                            cors_origin,
                        )
                        .await?;
                    } else {
                        calibration.lock().await.pending_cal_mode = Some(kind);
                        body.clear();
                        body.push_str(r#"{"ok":true}"#);
                        write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                    }
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("GET", "/api/v1/presets") => match render_presets_json(&mut body, control).await {
            Ok(()) => {
                write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
            }
            Err(err) => {
                write_http_response(socket, version, err, &body, cors_origin).await?;
            }
        },
        ("PUT", "/api/v1/presets") | ("POST", "/api/v1/presets") => {
            match handle_presets_update(body_str, &mut body, control, eeprom).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("POST", "/api/v1/presets/apply") => {
            match handle_presets_apply(body_str, &mut body, control, calibration, telemetry).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("GET", "/api/v1/control") => {
            match render_control_view_json(&mut body, control, calibration, telemetry).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("PUT", "/api/v1/control") | ("POST", "/api/v1/control") => {
            match handle_control_update(body_str, &mut body, control, calibration, telemetry).await
            {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("GET", "/api/v1/cc") => {
            match render_cc_view_json(&mut body, control, calibration, telemetry).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("GET", "/api/v1/pd") => match render_pd_view_json(&mut body, control, telemetry).await {
            Ok(()) => {
                write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
            }
            Err(err) => {
                write_http_response(socket, version, err, &body, cors_origin).await?;
            }
        },
        ("PUT", "/api/v1/cc") | ("POST", "/api/v1/cc") => {
            match handle_cc_update(body_str, &mut body, control, calibration, telemetry).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("PUT", "/api/v1/pd") | ("POST", "/api/v1/pd") => {
            match handle_pd_update(body_str, &mut body, control, telemetry, eeprom).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => {
                    write_http_response(socket, version, err, &body, cors_origin).await?;
                }
            }
        }
        ("GET", "/api/v1/wifi") => {
            match render_wifi_status_json(&mut body, eeprom, wifi_state).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("GET", "/api/v1/wifi/credentials") => {
            if cors_origin.is_some_and(|origin| !is_local_browser_origin(origin)) {
                write_error_body(
                    &mut body,
                    "FORBIDDEN",
                    "WiFi credential backup reads require local UI origin or non-browser client",
                    false,
                    None,
                );
                write_http_response(socket, version, "403 Forbidden", &body, cors_origin).await?;
            } else {
                match render_wifi_credentials_json(&mut body, eeprom).await {
                    Ok(()) => {
                        write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                    }
                    Err(err) => {
                        write_http_response(socket, version, err, &body, cors_origin).await?
                    }
                }
            }
        }
        ("POST", "/api/v1/wifi") => {
            match handle_wifi_set_http(body_str, &mut body, eeprom, wifi_state).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("DELETE", "/api/v1/wifi") => {
            match handle_wifi_clear_http(&mut body, eeprom, wifi_state).await {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("POST", "/api/v1/soft-reset") => match handle_soft_reset_http(body_str, &mut body) {
            Ok(()) => {
                write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
            }
            Err(status) => {
                write_http_response(socket, version, status, &body, cors_origin).await?;
            }
        },
        ("GET", "/api/v1/diagnostics") | ("GET", "/api/v1/diagnostics/export") => {
            match render_diagnostics_json(&mut body, eeprom, wifi_state, telemetry, calibration)
                .await
            {
                Ok(()) => {
                    write_http_response(socket, version, "200 OK", &body, cors_origin).await?;
                }
                Err(err) => write_http_response(socket, version, err, &body, cors_origin).await?,
            }
        }
        ("GET", _) => {
            write_error_body(&mut body, "UNSUPPORTED_OPERATION", "not found", false, None);
            write_http_response(socket, version, "404 Not Found", &body, cors_origin).await?;
        }
        _ => {
            write_error_body(
                &mut body,
                "INVALID_REQUEST",
                "only GET, PUT, POST, and DELETE are supported",
                false,
                None,
            );
            write_http_response(socket, version, "400 Bad Request", &body, cors_origin).await?;
        }
    }

    socket.flush().await?;
    Ok(())
}

fn write_json_string_escaped(buf: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => buf.push_str("\\\""),
            '\\' => buf.push_str("\\\\"),
            '\n' => buf.push_str("\\n"),
            '\r' => buf.push_str("\\r"),
            '\t' => buf.push_str("\\t"),
            c if c < ' ' => buf.push('?'),
            c => buf.push(c),
        }
    }
}

fn is_local_browser_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn write_error_body(
    buf: &mut String,
    code: &str,
    message: &str,
    retryable: bool,
    details_json: Option<&str>,
) {
    buf.clear();
    buf.push_str("{\"error\":{\"code\":\"");
    write_json_string_escaped(buf, code);
    buf.push_str("\",\"message\":\"");
    write_json_string_escaped(buf, message);
    buf.push_str("\",\"retryable\":");
    buf.push_str(if retryable { "true" } else { "false" });
    if let Some(details) = details_json {
        buf.push_str(",\"details\":");
        buf.push_str(details);
    }
    buf.push_str("}}");
}

fn parse_json_string_value(body: &str, key: &str) -> Option<String> {
    let idx = body.find(key)?;
    let colon = body[idx..].find(':')?;
    let rest = body[idx + colon + 1..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let mut chars = rest[1..].chars();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => {
                let escaped = chars.next()?;
                match escaped {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut code = 0_u32;
                        for _ in 0..4 {
                            code = (code << 4) | chars.next()?.to_digit(16)?;
                        }
                        out.push(core::char::from_u32(code)?);
                    }
                    _ => return None,
                }
            }
            _ => out.push(ch),
        }
    }
    None
}

fn parse_json_bool_value(body: &str, key: &str) -> Option<bool> {
    let idx = body.find(key)?;
    let colon = body[idx..].find(':')?;
    let rest = body[idx + colon + 1..].trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn wifi_state_name(state: WifiConnectionState) -> &'static str {
    match state {
        WifiConnectionState::Idle => "idle",
        WifiConnectionState::Connecting => "connecting",
        WifiConnectionState::Connected => "connected",
        WifiConnectionState::Error => "error",
    }
}

fn wifi_error_name(error: WifiErrorKind) -> &'static str {
    match error {
        WifiErrorKind::BadStaticConfig => "bad_static_config",
        WifiErrorKind::ConnectFailed => "connect_failed",
        WifiErrorKind::ConnectTimeout => "connect_timeout",
        WifiErrorKind::DhcpTimeout => "dhcp_timeout",
        WifiErrorKind::LinkLost => "link_lost",
    }
}

async fn read_wifi_status_identity(eeprom: &'static EepromMutex) -> (String, &'static str) {
    let user =
        {
            let mut guard = eeprom.lock().await;
            guard.read_wifi_blob().await.ok().and_then(|blob| {
                eeprom::decode_wifi_blob(&blob).map(|parts| String::from(parts.ssid))
            })
        };
    match user {
        Some(ssid) => (ssid, "user"),
        None => match WIFI_SSID {
            Some(ssid) => (String::from(ssid), "factory"),
            None => (String::new(), "none"),
        },
    }
}

fn append_wifi_status_fields(buf: &mut String, wifi: WifiState) {
    buf.push_str(",\"state\":\"");
    buf.push_str(wifi_state_name(wifi.state));
    buf.push_str("\",\"ip\":");
    if let Some(ip) = wifi.ipv4 {
        let octets = ip.octets();
        let _ = core::write!(
            buf,
            "\"{}.{}.{}.{}\"",
            octets[0],
            octets[1],
            octets[2],
            octets[3]
        );
    } else {
        buf.push_str("null");
    }
    buf.push_str(",\"last_error\":");
    if let Some(error) = wifi.last_error {
        buf.push('"');
        buf.push_str(wifi_error_name(error));
        buf.push('"');
    } else {
        buf.push_str("null");
    }
    buf.push('}');
}

pub(crate) async fn render_wifi_status_json(
    buf: &mut String,
    eeprom: &'static EepromMutex,
    wifi_state: &'static WifiStateMutex,
) -> Result<(), &'static str> {
    let (ssid, source) = read_wifi_status_identity(eeprom).await;
    let mut wifi = { *wifi_state.lock().await };
    if source == "none" {
        wifi.state = WifiConnectionState::Idle;
        wifi.ipv4 = None;
        wifi.gateway = None;
        wifi.last_error = None;
    }
    buf.clear();
    buf.push_str("{\"ssid\":\"");
    write_json_string_escaped(buf, &ssid);
    buf.push_str("\",\"source\":\"");
    buf.push_str(source);
    buf.push('"');
    append_wifi_status_fields(buf, wifi);
    Ok(())
}

pub(crate) async fn render_wifi_credentials_json(
    buf: &mut String,
    eeprom: &'static EepromMutex,
) -> Result<(), &'static str> {
    let credentials = read_wifi_credentials(eeprom).await;
    let source = match credentials.source {
        WifiCredentialSource::Factory => "factory",
        WifiCredentialSource::User => "user",
        WifiCredentialSource::None => "none",
    };
    buf.clear();
    buf.push_str("{\"ssid\":\"");
    write_json_string_escaped(buf, credentials.ssid.as_deref().unwrap_or(""));
    buf.push_str("\",\"psk\":\"");
    write_json_string_escaped(buf, credentials.psk.as_deref().unwrap_or(""));
    buf.push_str("\",\"source\":\"");
    buf.push_str(source);
    buf.push_str("\"}");
    Ok(())
}

async fn mark_wifi_reconfigure_pending(wifi_state: &'static WifiStateMutex) {
    let mut status = wifi_state.lock().await;
    status.state = WifiConnectionState::Connecting;
    status.ipv4 = None;
    status.gateway = None;
    status.last_error = None;
    status.reconfigure_requested = true;
}

async fn mark_wifi_clear_pending(wifi_state: &'static WifiStateMutex) {
    let mut status = wifi_state.lock().await;
    status.state = if WIFI_SSID.is_some() {
        WifiConnectionState::Connecting
    } else {
        WifiConnectionState::Idle
    };
    status.ipv4 = None;
    status.gateway = None;
    status.last_error = None;
    status.reconfigure_requested = true;
}

async fn wait_for_wifi_connected(wifi_state: &'static WifiStateMutex) {
    let start = now_ms32();
    while now_ms32().wrapping_sub(start) < 30_000 {
        let status = { *wifi_state.lock().await };
        if matches!(status.state, WifiConnectionState::Connected) && status.ipv4.is_some() {
            break;
        }
        Timer::after(Duration::from_millis(250)).await;
    }
}

pub(crate) async fn handle_wifi_set_http(
    body_in: &str,
    body_out: &mut String,
    eeprom: &'static EepromMutex,
    wifi_state: &'static WifiStateMutex,
) -> Result<(), &'static str> {
    let ssid = parse_json_string_value(body_in, "\"ssid\"").ok_or_else(|| {
        write_error_body(body_out, "INVALID_REQUEST", "missing ssid", false, None);
        "400 Bad Request"
    })?;
    let psk = parse_json_string_value(body_in, "\"psk\"").ok_or_else(|| {
        write_error_body(body_out, "INVALID_REQUEST", "missing psk", false, None);
        "400 Bad Request"
    })?;
    let blob = match eeprom::encode_wifi_blob(&ssid, &psk) {
        Ok(blob) => blob,
        Err(message) => {
            write_error_body(body_out, "INVALID_REQUEST", message, false, None);
            return Err("400 Bad Request");
        }
    };
    if eeprom.lock().await.write_wifi_blob(&blob).await.is_err() {
        write_error_body(body_out, "UNAVAILABLE", "EEPROM write failed", true, None);
        return Err("503 Service Unavailable");
    }
    mark_wifi_reconfigure_pending(wifi_state).await;
    if parse_json_bool_value(body_in, "\"wait\"").unwrap_or(false) {
        wait_for_wifi_connected(wifi_state).await;
    }
    render_wifi_status_json(body_out, eeprom, wifi_state).await
}

pub(crate) async fn handle_wifi_clear_http(
    body_out: &mut String,
    eeprom: &'static EepromMutex,
    wifi_state: &'static WifiStateMutex,
) -> Result<(), &'static str> {
    if eeprom.lock().await.clear_wifi_blob().await.is_err() {
        write_error_body(body_out, "UNAVAILABLE", "EEPROM clear failed", true, None);
        return Err("503 Service Unavailable");
    }
    mark_wifi_clear_pending(wifi_state).await;
    render_wifi_status_json(body_out, eeprom, wifi_state).await
}

pub(crate) async fn render_diagnostics_json(
    buf: &mut String,
    eeprom: &'static EepromMutex,
    wifi_state: &'static WifiStateMutex,
    telemetry: &'static TelemetryMutex,
    calibration: &'static CalibrationMutex,
) -> Result<(), &'static str> {
    let (ssid, source) = read_wifi_status_identity(eeprom).await;
    let wifi = { *wifi_state.lock().await };
    let status = telemetry.lock().await.last_status;
    buf.clear();
    buf.push_str("{\"schema_version\":1,\"redaction\":{\"psk\":true},\"firmware_version\":\"");
    write_json_string_escaped(buf, FW_VERSION);
    buf.push_str("\",\"wifi\":{\"ssid\":\"");
    write_json_string_escaped(buf, &ssid);
    buf.push_str("\",\"source\":\"");
    buf.push_str(source);
    buf.push_str("\",\"psk\":\"<redacted>\"");
    append_wifi_status_fields(buf, wifi);
    buf.push_str(",\"link_up\":");
    buf.push_str(if LINK_UP.load(Ordering::Relaxed) {
        "true"
    } else {
        "false"
    });
    let calibration_persistence_status = { calibration.lock().await.persistence_status };
    buf.push_str(",\"calibration_persistence\":{\"status\":\"");
    buf.push_str(calibration_persistence_status.as_str());
    buf.push_str("\"}");
    if let Some(status) = status {
        let _ = core::write!(
            buf,
            ",\"last_status\":{{\"uptime_ms\":{},\"fault_flags\":{}}}",
            status.uptime_ms,
            status.fault_flags
        );
    } else {
        buf.push_str(",\"last_status\":null");
    }
    buf.push('}');
    Ok(())
}

async fn socket_write_all(
    socket: &mut TcpSocket<'_>,
    mut buf: &[u8],
) -> Result<(), embassy_net::tcp::Error> {
    while !buf.is_empty() {
        let written = socket.write(buf).await?;
        if written == 0 {
            return Err(embassy_net::tcp::Error::ConnectionReset);
        }
        buf = &buf[written..];
    }
    Ok(())
}

async fn write_http_response(
    socket: &mut TcpSocket<'_>,
    version: &str,
    status_line: &str,
    body: &str,
    cors_origin: Option<&str>,
) -> Result<(), embassy_net::tcp::Error> {
    // Minimal CORS support to allow the LoadLynx web console (running on a
    // separate origin during development) to access the HTTP API.
    const CORS_ALLOW_METHODS: &str = "GET, PUT, POST, DELETE, OPTIONS";
    const CORS_ALLOW_HEADERS: &str = "Content-Type";
    const CORS_ALLOW_PRIVATE_NETWORK: &str = "true";
    const CORS_ALLOW_LOCAL_NETWORK: &str = "true";

    let allow_origin = cors_origin.unwrap_or("*");
    let vary_origin = if cors_origin.is_some() {
        "Vary: Origin\r\n"
    } else {
        ""
    };

    let mut head = String::new();
    let _ = core::write!(
        &mut head,
        "{} {}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Access-Control-Allow-Origin: {}\r\n\
         {}\
         Access-Control-Allow-Methods: {}\r\n\
         Access-Control-Allow-Headers: {}\r\n\
         Access-Control-Allow-Private-Network: {}\r\n\
         Access-Control-Allow-Local-Network: {}\r\n\
         Connection: close\r\n\
         Content-Length: {}\r\n\
         \r\n",
        version,
        status_line,
        allow_origin,
        vary_origin,
        CORS_ALLOW_METHODS,
        CORS_ALLOW_HEADERS,
        CORS_ALLOW_PRIVATE_NETWORK,
        CORS_ALLOW_LOCAL_NETWORK,
        body.len()
    );
    socket_write_all(socket, head.as_bytes()).await?;
    socket_write_all(socket, body.as_bytes()).await?;
    Ok(())
}

async fn write_sse_response_head(
    socket: &mut TcpSocket<'_>,
    cors_origin: Option<&str>,
) -> Result<(), embassy_net::tcp::Error> {
    const CORS_ALLOW_METHODS: &str = "GET, PUT, POST, DELETE, OPTIONS";
    const CORS_ALLOW_HEADERS: &str = "Content-Type";
    const CORS_ALLOW_PRIVATE_NETWORK: &str = "true";
    const CORS_ALLOW_LOCAL_NETWORK: &str = "true";

    let allow_origin = cors_origin.unwrap_or("*");
    let vary_origin = if cors_origin.is_some() {
        "Vary: Origin\r\n"
    } else {
        ""
    };

    let mut head = String::new();
    let _ = core::write!(
        &mut head,
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream\r\n\
         Cache-Control: no-cache\r\n\
         Access-Control-Allow-Origin: {}\r\n\
         {}\
         Access-Control-Allow-Methods: {}\r\n\
         Access-Control-Allow-Headers: {}\r\n\
         Access-Control-Allow-Private-Network: {}\r\n\
         Access-Control-Allow-Local-Network: {}\r\n\
         Connection: keep-alive\r\n\
         \r\n",
        allow_origin,
        vary_origin,
        CORS_ALLOW_METHODS,
        CORS_ALLOW_HEADERS,
        CORS_ALLOW_PRIVATE_NETWORK,
        CORS_ALLOW_LOCAL_NETWORK,
    );

    socket_write_all(socket, head.as_bytes()).await
}

/// Render the JSON body for `GET /api/v1/identity`.
///
/// On error this function writes an appropriate ErrorResponse into `buf` and
/// returns the HTTP status line to use.
async fn render_identity_json(
    buf: &mut String,
    wifi_state: &'static WifiStateMutex,
) -> Result<(), &'static str> {
    let wifi = {
        let guard = wifi_state.lock().await;
        *guard
    };

    // If we don't have a usable IPv4 config yet, treat the service as
    // temporarily unavailable.
    if !matches!(wifi.state, WifiConnectionState::Connected) || wifi.ipv4.is_none() {
        write_error_body(buf, "UNAVAILABLE", "Wi-Fi is not connected", true, None);
        return Err("503 Service Unavailable");
    }

    let ip = wifi.ipv4.unwrap();
    let octets = ip.octets();
    let names = wifi.mac.map(derive_device_names);

    buf.clear();
    buf.push('{');

    // device_id must be hardware-unique. A configured hostname is human-facing
    // and may be reused across devices, so it must not become the registry key.
    buf.push_str("\"device_id\":\"");
    if let Some(ref names) = names {
        write_json_string_escaped(buf, names.hostname.as_str());
    } else {
        write_json_string_escaped(buf, "llx-digital-01");
    }
    buf.push_str("\",");

    if let Some(ref names) = names {
        buf.push_str("\"hostname\":\"");
        write_json_string_escaped(buf, names.hostname_fqdn.as_str());
        buf.push_str("\",\"short_id\":\"");
        write_json_string_escaped(buf, names.short_id.as_str());
        buf.push_str("\",");
    }

    // digital_fw_version
    buf.push_str("\"digital_fw_version\":\"");
    write_json_string_escaped(buf, FW_VERSION);
    buf.push_str("\",");

    // firmware contract used by devd artifact matching and USB/LAN record merge.
    buf.push_str("\"firmware\":{");
    buf.push_str("\"target\":\"digital_esp32s3\",");
    buf.push_str("\"package_version\":\"");
    write_json_string_escaped(buf, env!("LOADLYNX_PACKAGE_VERSION"));
    buf.push_str("\",\"build_id\":\"");
    write_json_string_escaped(buf, FW_VERSION);
    buf.push_str("\",\"build_profile\":\"");
    write_json_string_escaped(buf, option_env!("LOADLYNX_FW_PROFILE").unwrap_or("unknown"));
    buf.push_str("\",\"target_triple\":\"");
    write_json_string_escaped(buf, option_env!("LOADLYNX_FW_TARGET").unwrap_or("unknown"));
    buf.push_str("\",\"source_digest\":\"");
    write_json_string_escaped(
        buf,
        option_env!("LOADLYNX_FW_SRC_DIGEST").unwrap_or("src unknown"),
    );
    buf.push_str("\",\"features\":[\"net_http\",\"mdns_dns_sd\",\"usb_cdc_jsonl\"],");
    buf.push_str("\"protocol\":\"loadlynx.cdc.v1\",");
    buf.push_str("\"defmt\":{\"enabled\":true,\"encoding\":\"defmt-espflash\"}},");

    buf.push_str("\"usb_bridge\":{");
    buf.push_str("\"transport\":\"usb_cdc_jsonl\",");
    buf.push_str("\"protocol\":\"loadlynx.cdc.v1\",");
    buf.push_str("\"lease_required\":true,");
    buf.push_str("\"framing\":\"lf_json\"},");

    // analog_fw_version: for now expose the compact HELLO fw_version as
    // 0xXXXXXXXX when available; otherwise "unknown".
    buf.push_str("\"analog_fw_version\":\"");
    let analog_raw = ANALOG_FW_VERSION_RAW.load(Ordering::Relaxed);
    if analog_raw != 0 {
        let s = format!("0x{:08x}", analog_raw);
        write_json_string_escaped(buf, &s);
    } else {
        write_json_string_escaped(buf, "unknown");
    }
    buf.push_str("\",");

    // protocol_version
    buf.push_str("\"protocol_version\":");
    let _ = core::write!(buf, "{}", PROTOCOL_VERSION);
    buf.push(',');

    // uptime_ms
    buf.push_str("\"uptime_ms\":");
    let _ = core::write!(buf, "{}", timestamp_ms());
    buf.push(',');

    // network block
    buf.push_str("\"network\":{");
    // ip
    buf.push_str("\"ip\":\"");
    let _ = core::write!(
        buf,
        "{}.{}.{}.{}",
        octets[0],
        octets[1],
        octets[2],
        octets[3]
    );
    buf.push_str("\",");
    // mac
    buf.push_str("\"mac\":\"");
    if let Some(ref names) = names {
        write_json_string_escaped(buf, names.mac_str.as_str());
    } else {
        write_json_string_escaped(buf, "unknown");
    }
    buf.push_str("\",");
    // hostname
    buf.push_str("\"hostname\":\"");
    if let Some(ref names) = names {
        write_json_string_escaped(buf, names.hostname_fqdn.as_str());
    } else if let Some(host) = WIFI_HOSTNAME {
        write_json_string_escaped(buf, host);
    } else {
        write_json_string_escaped(buf, "loadlynx-digital");
    }
    buf.push_str("\"},");

    // capabilities
    buf.push_str("\"capabilities\":{");
    buf.push_str("\"cc_supported\":true,");
    buf.push_str("\"cv_supported\":true,");
    buf.push_str("\"cp_supported\":true,");
    buf.push_str("\"presets_supported\":true,");
    buf.push_str("\"preset_count\":5,");
    buf.push_str("\"api_version\":\"2.0.0\"}");

    buf.push('}');
    Ok(())
}

/// Render the JSON body for `GET /api/v1/status` (single-shot snapshot).
async fn render_status_json(
    buf: &mut String,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    render_status_json_inner(buf, telemetry, false).await
}

async fn render_status_json_sse(
    buf: &mut String,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    // Allow offline snapshots to keep the SSE stream alive; the consumer can
    // inspect link_up to decide how to render.
    render_status_json_inner(buf, telemetry, true).await
}

async fn render_status_json_inner(
    buf: &mut String,
    telemetry: &'static TelemetryMutex,
    allow_offline: bool,
) -> Result<(), &'static str> {
    // Require the UART link to be up and at least one valid FastStatus frame.
    let link_up = LINK_UP.load(Ordering::Relaxed);
    let fast_ok = FAST_STATUS_OK_COUNT.load(Ordering::Relaxed);
    let last_good = LAST_GOOD_FRAME_MS.load(Ordering::Relaxed);
    let now = now_ms32();
    let age_ms = if last_good == 0 {
        u32::MAX
    } else {
        now.wrapping_sub(last_good)
    };

    if (!link_up || fast_ok == 0) && !allow_offline {
        let details = format!(r#"{{"last_frame_age_ms":{}}}"#, age_ms);
        write_error_body(
            buf,
            "LINK_DOWN",
            "UART link is down or no FastStatus frames received",
            true,
            Some(&details),
        );
        return Err("503 Service Unavailable");
    }

    let (status, analog_state, ui_reason, ui_reason_blink) = {
        let guard = telemetry.lock().await;
        let status = guard.last_status.unwrap_or(FastStatus::default());
        let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
        (
            status,
            analog_state,
            guard.snapshot.status_lines[4].clone(),
            guard.snapshot.blink_on,
        )
    };

    let hello_seen = HELLO_SEEN.load(Ordering::Relaxed);

    buf.clear();
    buf.push('{');

    // "status": { ... FastStatusJson ... }
    buf.push_str("\"status\":");
    write_fast_status_json(buf, &status);
    buf.push(',');

    // link_up / hello_seen
    buf.push_str("\"link_up\":");
    buf.push_str(if link_up { "true" } else { "false" });
    buf.push_str(",\"hello_seen\":");
    buf.push_str(if hello_seen { "true" } else { "false" });

    // analog_state
    buf.push_str(",\"analog_state\":\"");
    let analog_state_str = match analog_state {
        AnalogState::Offline => "offline",
        AnalogState::CalMissing => "cal_missing",
        AnalogState::Faulted => "faulted",
        AnalogState::Ready => "ready",
        AnalogState::MeasurementInvalid => "measurement_invalid",
    };
    write_json_string_escaped(buf, analog_state_str);
    buf.push_str("\",");

    // ui_reason (status line #5) + blink phase (debug aid for UX validation).
    buf.push_str("\"ui_reason\":\"");
    write_json_string_escaped(buf, ui_reason.as_str());
    buf.push_str("\",\"ui_reason_blink\":");
    buf.push_str(if ui_reason_blink { "true" } else { "false" });
    buf.push(',');

    // fault_flags_decoded
    buf.push_str("\"fault_flags_decoded\":[");
    let mut first = true;
    let faults = status.fault_flags;
    if faults & FAULT_OVERCURRENT != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "OVERCURRENT");
        buf.push('"');
        first = false;
    }
    if faults & FAULT_OVERVOLTAGE != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "OVERVOLTAGE");
        buf.push('"');
        first = false;
    }
    if faults & FAULT_MCU_OVER_TEMP != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "MCU_OVER_TEMP");
        buf.push('"');
        first = false;
    }
    if faults & FAULT_SINK_OVER_TEMP != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "SINK_OVER_TEMP");
        buf.push('"');
    }
    buf.push(']');

    // state_flags_decoded
    buf.push_str(",\"state_flags_decoded\":[");
    let mut first = true;
    let flags = status.state_flags;
    if flags & STATE_FLAG_REMOTE_ACTIVE != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "REMOTE_ACTIVE");
        buf.push('"');
        first = false;
    }
    if flags & STATE_FLAG_LINK_GOOD != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "LINK_GOOD");
        buf.push('"');
        first = false;
    }
    if flags & STATE_FLAG_ENABLED != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "ENABLED");
        buf.push('"');
        first = false;
    }
    if flags & STATE_FLAG_UV_LATCHED != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "UV_LATCHED");
        buf.push('"');
        first = false;
    }
    if flags & STATE_FLAG_POWER_LIMITED != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "POWER_LIMITED");
        buf.push('"');
        first = false;
    }
    if flags & STATE_FLAG_CURRENT_LIMITED != 0 {
        if !first {
            buf.push(',');
        }
        buf.push('"');
        write_json_string_escaped(buf, "CURRENT_LIMITED");
        buf.push('"');
    }
    buf.push(']');

    buf.push('}');
    Ok(())
}

async fn handle_status_sse(
    socket: &mut TcpSocket<'_>,
    telemetry: &'static TelemetryMutex,
    cors_origin: Option<&str>,
) -> Result<(), embassy_net::tcp::Error> {
    // Conservative rate to keep CPU/stack usage low while still improving
    // smoothness over 400 ms polling.
    const SSE_INTERVAL_MS: u64 = 200;

    if STATUS_SSE_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let mut body = String::new();
        write_error_body(
            &mut body,
            "UNAVAILABLE",
            "status SSE stream already active",
            true,
            None,
        );
        write_http_response(
            socket,
            "HTTP/1.1",
            "503 Service Unavailable",
            &body,
            cors_origin,
        )
        .await?;
        return Ok(());
    }

    struct ClearSseActive;
    impl Drop for ClearSseActive {
        fn drop(&mut self) {
            STATUS_SSE_ACTIVE.store(false, Ordering::Release);
        }
    }
    let _guard = ClearSseActive;

    write_sse_response_head(socket, cors_origin).await?;

    let mut json_body = String::new();
    let mut frame = String::new();

    loop {
        match render_status_json_sse(&mut json_body, telemetry).await {
            Ok(()) => {
                frame.clear();
                frame.push_str("event: status\r\n");
                frame.push_str("data: ");
                frame.push_str(&json_body);
                frame.push_str("\r\n\r\n");
                socket_write_all(socket, frame.as_bytes()).await?;
                socket.flush().await?;
            }
            Err(err_status) => {
                frame.clear();
                frame.push_str("event: error\r\n");
                frame.push_str("data: \"");
                write_json_string_escaped(&mut frame, err_status);
                frame.push_str("\"\r\n\r\n");
                socket_write_all(socket, frame.as_bytes()).await?;
                socket.flush().await?;
                return Ok(());
            }
        }

        Timer::after(Duration::from_millis(SSE_INTERVAL_MS)).await;
    }
}

fn write_fast_status_json(buf: &mut String, status: &FastStatus) {
    buf.push('{');
    let _ = core::write!(buf, "\"uptime_ms\":{}", status.uptime_ms);
    let _ = core::write!(buf, ",\"mode\":{}", status.mode);
    let _ = core::write!(buf, ",\"state_flags\":{}", status.state_flags);
    let _ = core::write!(
        buf,
        ",\"enable\":{}",
        if status.enable { "true" } else { "false" }
    );
    let _ = core::write!(buf, ",\"target_value\":{}", status.target_value);
    let _ = core::write!(buf, ",\"i_local_ma\":{}", status.i_local_ma);
    let _ = core::write!(buf, ",\"i_remote_ma\":{}", status.i_remote_ma);
    let _ = core::write!(buf, ",\"v_local_mv\":{}", status.v_local_mv);
    let _ = core::write!(buf, ",\"v_remote_mv\":{}", status.v_remote_mv);
    let _ = core::write!(buf, ",\"calc_p_mw\":{}", status.calc_p_mw);
    let _ = core::write!(buf, ",\"dac_headroom_mv\":{}", status.dac_headroom_mv);
    let _ = core::write!(buf, ",\"loop_error\":{}", status.loop_error);
    let _ = core::write!(buf, ",\"sink_core_temp_mc\":{}", status.sink_core_temp_mc);
    let _ = core::write!(
        buf,
        ",\"sink_exhaust_temp_mc\":{}",
        status.sink_exhaust_temp_mc
    );
    let _ = core::write!(buf, ",\"mcu_temp_mc\":{}", status.mcu_temp_mc);
    let _ = core::write!(buf, ",\"fault_flags\":{}", status.fault_flags);

    if let Some(v) = status.cal_kind {
        let _ = core::write!(buf, ",\"cal_kind\":{}", v);
    }
    if let Some(v) = status.raw_v_nr_100uv {
        let _ = core::write!(buf, ",\"raw_v_nr_100uv\":{}", v);
    }
    if let Some(v) = status.raw_v_rmt_100uv {
        let _ = core::write!(buf, ",\"raw_v_rmt_100uv\":{}", v);
    }
    if let Some(v) = status.raw_cur_100uv {
        let _ = core::write!(buf, ",\"raw_cur_100uv\":{}", v);
    }
    if let Some(v) = status.raw_dac_code {
        let _ = core::write!(buf, ",\"raw_dac_code\":{}", v);
    }
    buf.push('}');
}

// ---- Presets / Control (v1 frozen) -----------------------------------------

fn mode_to_json_str(mode: LoadMode) -> &'static str {
    match mode {
        LoadMode::Cc => "cc",
        LoadMode::Cv => "cv",
        LoadMode::Cp => "cp",
        LoadMode::Reserved(_) => "cc",
    }
}

fn write_preset_json(buf: &mut String, preset: &control::Preset) {
    buf.push('{');
    let _ = core::write!(buf, "\"preset_id\":{}", preset.preset_id);
    buf.push_str(",\"mode\":\"");
    write_json_string_escaped(buf, mode_to_json_str(preset.mode));
    buf.push('"');
    let _ = core::write!(buf, ",\"target_p_mw\":{}", preset.target_p_mw);
    let _ = core::write!(buf, ",\"target_i_ma\":{}", preset.target_i_ma);
    let _ = core::write!(buf, ",\"target_v_mv\":{}", preset.target_v_mv);
    let _ = core::write!(buf, ",\"min_v_mv\":{}", preset.min_v_mv);
    let _ = core::write!(buf, ",\"max_i_ma_total\":{}", preset.max_i_ma_total);
    let _ = core::write!(buf, ",\"max_p_mw\":{}", preset.max_p_mw);
    buf.push('}');
}

pub(crate) async fn render_presets_json(
    buf: &mut String,
    control: &'static ControlMutex,
) -> Result<(), &'static str> {
    let presets = {
        let guard = control.lock().await;
        guard.presets
    };

    buf.clear();
    buf.push('{');
    buf.push_str("\"presets\":[");
    for (idx, p) in presets.iter().enumerate() {
        if idx != 0 {
            buf.push(',');
        }
        write_preset_json(buf, p);
    }
    buf.push_str("]}");
    Ok(())
}

pub(crate) async fn render_control_view_json(
    buf: &mut String,
    control: &'static ControlMutex,
    calibration: &'static CalibrationMutex,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    let cal_mode = { calibration.lock().await.cal_mode };
    let (active_preset_id, output_enabled, preset) = {
        let guard = control.lock().await;
        let effective = guard.effective_output_command(cal_mode);
        (
            guard.active_preset_id,
            effective.output_enabled,
            effective.preset,
        )
    };

    let uv_latched = {
        let guard = telemetry.lock().await;
        guard
            .last_status
            .map(|s| (s.state_flags & STATE_FLAG_UV_LATCHED) != 0)
            .unwrap_or(false)
    };

    buf.clear();
    buf.push('{');
    let _ = core::write!(buf, "\"active_preset_id\":{}", active_preset_id);
    buf.push_str(",\"output_enabled\":");
    buf.push_str(if output_enabled { "true" } else { "false" });
    buf.push_str(",\"uv_latched\":");
    buf.push_str(if uv_latched { "true" } else { "false" });
    buf.push_str(",\"preset\":");
    write_preset_json(buf, &preset);
    buf.push('}');
    Ok(())
}

fn parse_json_bool(body: &str, key: &str) -> Result<bool, &'static str> {
    let idx = body.find(key).ok_or("missing field")?;
    let colon = body[idx..].find(':').ok_or("missing ':'")?;
    let value_str = body[idx + colon + 1..].trim_start();
    if value_str.starts_with("true") {
        Ok(true)
    } else if value_str.starts_with("false") {
        Ok(false)
    } else {
        Err("expected boolean")
    }
}

fn parse_json_i64(body: &str, key: &str) -> Result<i64, &'static str> {
    let idx = body.find(key).ok_or("missing field")?;
    let colon = body[idx..].find(':').ok_or("missing ':'")?;
    let mut value_str = body[idx + colon + 1..].trim_start();
    let mut end = 0usize;
    for ch in value_str.chars() {
        if ch == '-' || ch.is_ascii_digit() {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    value_str = &value_str[..end];
    value_str.parse::<i64>().map_err(|_| "expected integer")
}

fn parse_json_i64_optional(body: &str, key: &str) -> Result<Option<i64>, &'static str> {
    let Some(idx) = body.find(key) else {
        return Ok(None);
    };
    let colon = body[idx..].find(':').ok_or("missing ':'")?;
    let mut value_str = body[idx + colon + 1..].trim_start();
    let mut end = 0usize;
    for ch in value_str.chars() {
        if ch == '-' || ch.is_ascii_digit() {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    value_str = &value_str[..end];
    let v = value_str.parse::<i64>().map_err(|_| "expected integer")?;
    Ok(Some(v))
}

fn parse_json_str<'a>(body: &'a str, key: &str) -> Result<&'a str, &'static str> {
    let idx = body.find(key).ok_or("missing field")?;
    let colon = body[idx..].find(':').ok_or("missing ':'")?;
    let rest = body[idx + colon + 1..].trim_start();
    if !rest.starts_with('"') {
        return Err("expected string");
    }
    let rest = &rest[1..];
    let end = rest.find('"').ok_or("unterminated string")?;
    Ok(&rest[..end])
}

fn parse_preset_json(body: &str) -> Result<control::Preset, &'static str> {
    let preset_id = parse_json_i64(body, "\"preset_id\"")?;
    if !(1..=5).contains(&preset_id) {
        return Err("preset_id out of range (1..=5)");
    }
    let mode_s = parse_json_str(body, "\"mode\"")?;
    let mode = match mode_s {
        "cc" => LoadMode::Cc,
        "cv" => LoadMode::Cv,
        "cp" => LoadMode::Cp,
        _ => return Err("unsupported mode (expected \"cc\", \"cv\" or \"cp\")"),
    };

    let target_p_mw = parse_json_i64_optional(body, "\"target_p_mw\"")?;
    if mode == LoadMode::Cp && target_p_mw.is_none() {
        return Err("missing field target_p_mw for mode=\"cp\"");
    }

    let target_i_ma = parse_json_i64(body, "\"target_i_ma\"")?;
    let target_v_mv = parse_json_i64(body, "\"target_v_mv\"")?;
    let min_v_mv = parse_json_i64(body, "\"min_v_mv\"")?;
    let max_i_ma_total = parse_json_i64(body, "\"max_i_ma_total\"")?;
    let max_p_mw = parse_json_i64(body, "\"max_p_mw\"")?;

    Ok(control::Preset {
        preset_id: preset_id as u8,
        mode,
        target_p_mw: target_p_mw.unwrap_or(0).max(0) as u32,
        target_i_ma: target_i_ma as i32,
        target_v_mv: target_v_mv as i32,
        min_v_mv: min_v_mv as i32,
        max_i_ma_total: max_i_ma_total as i32,
        max_p_mw: max_p_mw.max(0) as u32,
    })
}

pub(crate) async fn handle_presets_update(
    body_in: &str,
    body_out: &mut String,
    control: &'static ControlMutex,
    eeprom: &'static EepromMutex,
) -> Result<(), &'static str> {
    let mut preset = match parse_preset_json(body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    // CP contract: do not silently clamp critical target fields; report limit violations.
    if preset.mode == LoadMode::Cp {
        let hard_max_p = crate::LIMIT_PROFILE_DEFAULT.max_p_mw;
        if preset.max_p_mw > hard_max_p {
            write_error_body(
                body_out,
                "LIMIT_VIOLATION",
                "max_p_mw exceeds hard limit",
                false,
                None,
            );
            return Err("422 Unprocessable Entity");
        }
        if preset.target_p_mw > hard_max_p {
            write_error_body(
                body_out,
                "LIMIT_VIOLATION",
                "target_p_mw exceeds hard limit",
                false,
                None,
            );
            return Err("422 Unprocessable Entity");
        }
        if preset.target_p_mw > preset.max_p_mw {
            write_error_body(
                body_out,
                "LIMIT_VIOLATION",
                "target_p_mw must be <= max_p_mw",
                false,
                None,
            );
            return Err("422 Unprocessable Entity");
        }
    } else {
        // Stable schema: keep target_p_mw defined but ignored unless mode=cp.
        preset.target_p_mw = 0;
    }
    preset = preset.clamp();

    let updated = {
        let mut guard = control.lock().await;
        let idx = (preset.preset_id - 1) as usize;
        if idx >= control::PRESET_COUNT {
            write_error_body(
                body_out,
                "LIMIT_VIOLATION",
                "preset_id out of range",
                false,
                None,
            );
            return Err("422 Unprocessable Entity");
        }

        let old_presets = guard.presets;
        let old_saved = guard.saved;
        let old_dirty = guard.dirty;
        let old_output = guard.output_enabled;
        let old_calibration_override = guard.calibration_cc_override;
        let old_calibration_restore_output = guard.calibration_restore_output_enabled();
        let prev_mode = guard.presets[idx].mode;
        guard.presets[idx] = preset;
        // ApplyPreset and any mode change MUST force output OFF (if this affects the active preset).
        if guard.active_preset_id == preset.preset_id && prev_mode != preset.mode {
            guard.force_output_off();
        }

        // Persist presets blob to EEPROM (saved snapshot is the persisted baseline).
        let mut next_saved = guard.saved;
        let persist_needed = next_saved[idx] != preset;
        next_saved[idx] = preset;

        if persist_needed {
            let blob = control::encode_presets_blob(&next_saved);
            let write_ok = {
                let mut ep = eeprom.lock().await;
                ep.write_presets_blob(&blob).await.is_ok()
            };
            if !write_ok {
                // Roll back in-RAM state on persistence failure.
                guard.presets = old_presets;
                guard.saved = old_saved;
                guard.dirty = old_dirty;
                guard.restore_calibration_output_state(
                    old_output,
                    old_calibration_override,
                    old_calibration_restore_output,
                );
                write_error_body(body_out, "UNAVAILABLE", "EEPROM write failed", true, None);
                return Err("503 Service Unavailable");
            }
        }

        guard.saved = next_saved;
        guard.dirty[idx] = false;
        bump_control_rev();
        guard.presets[idx]
    };

    body_out.clear();
    write_preset_json(body_out, &updated);
    Ok(())
}

struct PresetsApplyRequest {
    preset_id: u8,
}

fn parse_presets_apply_json(body: &str) -> Result<PresetsApplyRequest, &'static str> {
    let preset_id = parse_json_i64(body, "\"preset_id\"")?;
    if !(1..=5).contains(&preset_id) {
        return Err("preset_id out of range (1..=5)");
    }
    Ok(PresetsApplyRequest {
        preset_id: preset_id as u8,
    })
}

pub(crate) async fn handle_presets_apply(
    body_in: &str,
    body_out: &mut String,
    control: &'static ControlMutex,
    calibration: &'static CalibrationMutex,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    let parsed = match parse_presets_apply_json(body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    {
        let mut guard = control.lock().await;
        guard.activate_preset(parsed.preset_id);
        bump_control_rev();
    }

    render_control_view_json(body_out, control, calibration, telemetry).await
}

struct ControlUpdateRequest {
    output_enabled: bool,
}

fn parse_control_update_json(body: &str) -> Result<ControlUpdateRequest, &'static str> {
    let output_enabled = parse_json_bool(body, "\"output_enabled\"")?;
    Ok(ControlUpdateRequest { output_enabled })
}

async fn ensure_output_enable_allowed(
    body_out: &mut String,
    control: &'static ControlMutex,
    cal_mode: CalKind,
) -> Result<(), &'static str> {
    // Match the on-device LOAD gating semantics:
    // - fault_flags / link down => block enable
    // - UVLO latch does NOT block enable (it is cleared on an OFF->ON edge analog-side)
    if crate::LAST_FAULT_FLAGS.load(Ordering::Relaxed) != 0 {
        write_error_body(
            body_out,
            "ANALOG_FAULTED",
            "analog board is faulted",
            false,
            None,
        );
        return Err("409 Conflict");
    }
    if !LINK_UP.load(Ordering::Relaxed) {
        write_error_body(body_out, "LINK_DOWN", "UART link is down", true, None);
        return Err("503 Service Unavailable");
    }
    let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
    match analog_state {
        AnalogState::Faulted => {
            write_error_body(
                body_out,
                "ANALOG_FAULTED",
                "analog board is faulted",
                false,
                None,
            );
            return Err("409 Conflict");
        }
        // NOTE: AnalogState::CalMissing currently means "not producing enable"
        // (FastStatus.enable == false). This is NOT a reliable indicator of
        // missing calibration, and blocking output ON here would create a
        // deadlock: the UI cannot enable output, and the analog side can
        // never transition into "Ready".
        //
        // True safety gating still happens on the analog side:
        // CAL_READY / fault flags / uv_latched => effective output=0.
        AnalogState::CalMissing => {}
        AnalogState::Offline => {
            write_error_body(body_out, "LINK_DOWN", "analog board is offline", true, None);
            return Err("503 Service Unavailable");
        }
        AnalogState::Ready => {}
        AnalogState::MeasurementInvalid => {}
    }

    // Pre-check UVLO inhibit (V_main <= min_v) and refuse enabling so we don't
    // trigger an analog-side UVLO latch when the system is already undervoltage
    // before the enable attempt.
    let min_v_mv = {
        control
            .lock()
            .await
            .effective_output_command(cal_mode)
            .preset
            .min_v_mv
    };
    if min_v_mv > 0 && crate::LAST_GOOD_FRAME_MS.load(Ordering::Relaxed) != 0 {
        let v_main_mv = crate::LAST_V_MAIN_MV.load(Ordering::Relaxed);
        if v_main_mv <= min_v_mv.max(0) {
            write_error_body(
                body_out,
                "UVLO",
                "v_main below min_v; refusing enable",
                true,
                None,
            );
            return Err("409 Conflict");
        }
    }

    Ok(())
}

pub(crate) async fn handle_control_update(
    body_in: &str,
    body_out: &mut String,
    control: &'static ControlMutex,
    calibration: &'static CalibrationMutex,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    let parsed = match parse_control_update_json(body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    let cal_mode = { calibration.lock().await.cal_mode };
    let needs_live_enable = if control::calibration_mode_uses_cc_override(cal_mode) {
        let guard = control.lock().await;
        guard
            .calibration_cc_override
            .map(|override_state| override_state.target_i_ma != 0)
            .unwrap_or(false)
    } else {
        true
    };

    // Safety: enabling output requires a healthy link + ready analog.
    if parsed.output_enabled && needs_live_enable {
        ensure_output_enable_allowed(body_out, control, cal_mode).await?;
    }

    {
        let mut guard = control.lock().await;
        if control::calibration_mode_uses_cc_override(cal_mode) {
            if !guard.set_calibration_output_enabled(parsed.output_enabled) {
                write_error_body(
                    body_out,
                    "INVALID_STATE",
                    "calibration output target not set; use /api/v1/cc first",
                    false,
                    None,
                );
                return Err("409 Conflict");
            }
        } else {
            guard.set_normal_output_enabled(parsed.output_enabled);
        }
        bump_control_rev();
    }

    render_control_view_json(body_out, control, calibration, telemetry).await
}

/// Render the JSON body for `GET /api/v1/cc`.
async fn render_cc_view_json(
    buf: &mut String,
    control: &'static ControlMutex,
    calibration: &'static CalibrationMutex,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    let link_up = LINK_UP.load(Ordering::Relaxed);
    if !link_up {
        write_error_body(buf, "LINK_DOWN", "UART link is down", true, None);
        return Err("503 Service Unavailable");
    }

    let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
    match analog_state {
        AnalogState::Faulted => {
            write_error_body(
                buf,
                "ANALOG_FAULTED",
                "analog board is faulted",
                false,
                None,
            );
            return Err("409 Conflict");
        }
        // See handle_control_update(): CalMissing is not a reliable calibration indicator.
        AnalogState::CalMissing => {}
        AnalogState::Offline => {
            write_error_body(buf, "LINK_DOWN", "analog board is offline", true, None);
            return Err("503 Service Unavailable");
        }
        AnalogState::MeasurementInvalid | AnalogState::Ready => {}
    }

    let status = {
        let guard = telemetry.lock().await;
        guard.last_status.unwrap_or(FastStatus::default())
    };

    let limit: LimitProfile = LIMIT_PROFILE_DEFAULT;
    let i_total = status.i_local_ma + status.i_remote_ma;
    let v_main = if (status.state_flags & STATE_FLAG_REMOTE_ACTIVE) != 0 {
        status.v_remote_mv
    } else {
        status.v_local_mv
    };

    let cal_mode = { calibration.lock().await.cal_mode };
    let (setpoint_i_ma, load_enabled) = if control::calibration_mode_uses_cc_override(cal_mode) {
        let effective = {
            let guard = control.lock().await;
            guard.effective_output_command(cal_mode)
        };
        (effective.preset.target_i_ma, effective.output_enabled)
    } else {
        // Digital-side CC setpoint derived from the shared encoder value.
        let setpoint_i_ma = {
            let steps = ENCODER_VALUE.load(Ordering::SeqCst);
            let raw = steps.saturating_mul(ENCODER_STEP_MA);
            raw.clamp(TARGET_I_MIN_MA, TARGET_I_MAX_MA)
        };
        let load_enabled = LOAD_SWITCH_ENABLED.load(Ordering::SeqCst) && setpoint_i_ma != 0;
        (setpoint_i_ma, load_enabled)
    };
    let effective_i_ma = if load_enabled { setpoint_i_ma } else { 0 };

    buf.clear();
    buf.push('{');
    // enable (load switch) + setpoint + effective
    buf.push_str("\"enable\":");
    buf.push_str(if load_enabled { "true" } else { "false" });
    buf.push_str(",\"target_i_ma\":");
    let _ = core::write!(buf, "{}", setpoint_i_ma);
    buf.push_str(",\"effective_i_ma\":");
    let _ = core::write!(buf, "{}", effective_i_ma);

    // limit_profile
    buf.push_str(",\"limit_profile\":{");
    let _ = core::write!(buf, "\"max_i_ma\":{}", limit.max_i_ma);
    let _ = core::write!(buf, ",\"max_p_mw\":{}", limit.max_p_mw);
    let _ = core::write!(buf, ",\"ovp_mv\":{}", limit.ovp_mv);
    let _ = core::write!(buf, ",\"temp_trip_mc\":{}", limit.temp_trip_mc);
    let _ = core::write!(buf, ",\"thermal_derate_pct\":{}", limit.thermal_derate_pct);
    buf.push('}');

    // protection config: minimal v0 implementation.
    buf.push_str(",\"protection\":{");
    buf.push_str("\"voltage_mode\":\"protect\",");
    buf.push_str("\"power_mode\":\"protect\"}");

    // Derived measurements
    buf.push_str(",\"i_total_ma\":");
    let _ = core::write!(buf, "{}", i_total);
    buf.push_str(",\"v_main_mv\":");
    let _ = core::write!(buf, "{}", v_main);
    buf.push_str(",\"p_main_mw\":");
    let _ = core::write!(buf, "{}", status.calc_p_mw);

    buf.push('}');
    Ok(())
}

/// Handle `PUT /api/v1/cc`: minimal v0 implementation that accepts `enable`
/// and `target_i_ma` and maps them onto the existing encoder-driven CC
/// control path. Limit fields and protection modes are currently ignored.
async fn handle_cc_update(
    body_in: &str,
    body_out: &mut String,
    control: &'static ControlMutex,
    calibration: &'static CalibrationMutex,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    let link_up = LINK_UP.load(Ordering::Relaxed);
    if !link_up {
        write_error_body(body_out, "LINK_DOWN", "UART link is down", true, None);
        return Err("503 Service Unavailable");
    }

    let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
    match analog_state {
        AnalogState::Faulted => {
            write_error_body(
                body_out,
                "ANALOG_FAULTED",
                "analog board is faulted",
                false,
                None,
            );
            return Err("409 Conflict");
        }
        // See handle_control_update(): CalMissing is not a reliable calibration indicator.
        // Blocking here would break calibration-page Set Output before the current-channel
        // override gets a chance to drive the SetMode path.
        AnalogState::CalMissing => {}
        AnalogState::Offline => {
            write_error_body(body_out, "LINK_DOWN", "analog board is offline", true, None);
            return Err("503 Service Unavailable");
        }
        AnalogState::Ready => {}
        AnalogState::MeasurementInvalid => {}
    }

    let parsed = match parse_cc_update_json(body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    // Range checks: clamp against the software profile; out-of-range is a hard error.
    let limit = LIMIT_PROFILE_DEFAULT;
    if parsed.target_i_ma < TARGET_I_MIN_MA
        || parsed.target_i_ma > TARGET_I_MAX_MA
        || parsed.target_i_ma > limit.max_i_ma
    {
        let details = format!(
            r#"{{"target_i_ma":{},"max_i_ma":{}}}"#,
            parsed.target_i_ma, limit.max_i_ma
        );
        write_error_body(
            body_out,
            "LIMIT_VIOLATION",
            "target current exceeds allowed range",
            false,
            Some(&details),
        );
        return Err("422 Unprocessable Entity");
    }

    let cal_mode = { calibration.lock().await.cal_mode };
    if control::calibration_mode_uses_cc_override(cal_mode) {
        let setpoint_i_ma = parsed.target_i_ma.clamp(TARGET_I_MIN_MA, TARGET_I_MAX_MA);
        let load_enabled = parsed.enable && setpoint_i_ma != 0;
        if load_enabled {
            ensure_output_enable_allowed(body_out, control, cal_mode).await?;
        }
        {
            let mut guard = control.lock().await;
            guard.set_calibration_cc_override(setpoint_i_ma, load_enabled);
        }
        bump_control_rev();
        return render_cc_view_json(body_out, control, calibration, telemetry).await;
    }

    // Update digital-side CC model (setpoint + load switch), applying rule A:
    // if setpoint becomes 0, force load_enabled=false (even if request asked for true).
    let max_steps = TARGET_I_MAX_MA / ENCODER_STEP_MA;
    let steps = (parsed.target_i_ma / ENCODER_STEP_MA).clamp(0, max_steps);
    ENCODER_VALUE.store(steps, Ordering::SeqCst);
    let setpoint_i_ma =
        (steps.saturating_mul(ENCODER_STEP_MA)).clamp(TARGET_I_MIN_MA, TARGET_I_MAX_MA);
    let load_enabled = parsed.enable && setpoint_i_ma != 0;
    LOAD_SWITCH_ENABLED.store(load_enabled, Ordering::SeqCst);

    // Reuse the GET /cc view to report the updated state back to the caller.
    render_cc_view_json(body_out, control, calibration, telemetry).await
}

/// Render the JSON body for `GET /api/v1/pd`.
async fn render_pd_view_json(
    buf: &mut String,
    control_mutex: &'static ControlMutex,
    telemetry: &'static TelemetryMutex,
) -> Result<(), &'static str> {
    let link_up = LINK_UP.load(Ordering::Relaxed);
    if !link_up {
        write_error_body(buf, "LINK_DOWN", "UART link is down", true, None);
        return Err("503 Service Unavailable");
    }

    let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
    match analog_state {
        AnalogState::Faulted => {
            write_error_body(
                buf,
                "ANALOG_FAULTED",
                "analog board is faulted",
                false,
                None,
            );
            return Err("409 Conflict");
        }
        AnalogState::Offline => {
            write_error_body(buf, "LINK_DOWN", "analog board is offline", true, None);
            return Err("503 Service Unavailable");
        }
        AnalogState::MeasurementInvalid | AnalogState::CalMissing | AnalogState::Ready => {}
    }

    let (saved, allow_extended_voltage) = {
        let guard = control_mutex.lock().await;
        (guard.pd_saved, guard.allow_extended_voltage)
    };
    let ack_pending = crate::PD_REQ_ACK_PENDING.load(Ordering::Relaxed);
    let last_code = crate::PD_LAST_RESULT_CODE.load(Ordering::Relaxed);
    let last_ms = crate::PD_LAST_RESULT_MS.load(Ordering::Relaxed);

    let status = {
        let guard = telemetry.lock().await;
        guard.last_pd_status.clone()
    };

    buf.clear();
    buf.push('{');

    // Availability policy: GET /api/v1/pd must not fail just because PD is not
    // attached or PD_STATUS has not arrived yet. In those cases, return a
    // detached view with empty capabilities.
    let Some(status) = status else {
        buf.push_str("\"attached\":false");
        buf.push_str(",\"contract_mv\":null");
        buf.push_str(",\"contract_ma\":null");
        buf.push_str(",\"fixed_pdos\":[]");
        buf.push_str(",\"pps_pdos\":[]");
        buf.push_str(",\"epr_active\":false");
        buf.push_str(",\"epr_avs_pdos\":[]");
        buf.push_str(",\"allow_extended_voltage\":");
        buf.push_str(if allow_extended_voltage {
            "true"
        } else {
            "false"
        });

        // Saved config
        buf.push_str(",\"saved\":{");
        buf.push_str("\"mode\":\"");
        buf.push_str(match saved.mode {
            crate::control::PdMode::Fixed => "fixed",
            crate::control::PdMode::Pps => "pps",
        });
        buf.push('"');
        let _ = core::write!(
            buf,
            ",\"fixed_object_pos\":{},\"pps_object_pos\":{},\"target_mv\":{},\"pps_target_mv\":{},\"i_req_ma\":{}",
            saved.fixed_object_pos,
            saved.pps_object_pos,
            saved.target_mv,
            saved.pps_target_mv,
            saved.i_req_ma
        );
        buf.push('}');

        // Apply state (best-effort snapshot).
        buf.push_str(",\"apply\":{");
        buf.push_str("\"pending\":");
        buf.push_str(if ack_pending { "true" } else { "false" });
        if last_code != 0 {
            buf.push_str(",\"last\":{");
            buf.push_str("\"code\":\"");
            buf.push_str(match last_code {
                1 => "ok",
                2 => "nack",
                3 => "timeout",
                4 => "persist_fail",
                _ => "failed",
            });
            buf.push('"');
            let _ = core::write!(buf, ",\"at_ms\":{}", last_ms);
            buf.push('}');
        }
        buf.push('}');

        buf.push('}');
        return Ok(());
    };

    buf.push_str("\"attached\":");
    buf.push_str(if status.attached { "true" } else { "false" });
    buf.push_str(",\"contract_mv\":");
    if status.attached {
        let _ = core::write!(buf, "{}", status.contract_mv);
    } else {
        buf.push_str("null");
    }
    buf.push_str(",\"contract_ma\":");
    if status.attached {
        let _ = core::write!(buf, "{}", status.contract_ma);
    } else {
        buf.push_str("null");
    }

    // Capabilities
    buf.push_str(",\"fixed_pdos\":[");
    for (i, pdo) in status.fixed_pdos.iter().enumerate() {
        if i != 0 {
            buf.push(',');
        }
        let pos = if pdo.pos != 0 { pdo.pos } else { (i + 1) as u8 };
        let _ = core::write!(
            buf,
            "{{\"pos\":{},\"mv\":{},\"max_ma\":{}}}",
            pos,
            pdo.mv,
            pdo.max_ma
        );
    }
    buf.push(']');

    buf.push_str(",\"pps_pdos\":[");
    for (i, pdo) in status.pps_pdos.iter().enumerate() {
        if i != 0 {
            buf.push(',');
        }
        let pos = if pdo.pos != 0 { pdo.pos } else { (i + 1) as u8 };
        let _ = core::write!(
            buf,
            "{{\"pos\":{},\"min_mv\":{},\"max_mv\":{},\"max_ma\":{}}}",
            pos,
            pdo.min_mv,
            pdo.max_mv,
            pdo.max_ma
        );
    }
    buf.push(']');

    buf.push_str(",\"epr_active\":");
    buf.push_str(if status.epr_active { "true" } else { "false" });

    buf.push_str(",\"epr_avs_pdos\":[");
    for (i, pdo) in status.epr_avs_pdos.iter().enumerate() {
        if i != 0 {
            buf.push(',');
        }
        let pos = if pdo.pos != 0 { pdo.pos } else { (i + 8) as u8 };
        let _ = core::write!(
            buf,
            "{{\"pos\":{},\"min_mv\":{},\"max_mv\":{},\"pdp_w\":{}}}",
            pos,
            pdo.min_mv,
            pdo.max_mv,
            pdo.pdp_w
        );
    }
    buf.push(']');

    buf.push_str(",\"allow_extended_voltage\":");
    buf.push_str(if allow_extended_voltage {
        "true"
    } else {
        "false"
    });

    // Saved config
    buf.push_str(",\"saved\":{");
    buf.push_str("\"mode\":\"");
    buf.push_str(match saved.mode {
        crate::control::PdMode::Fixed => "fixed",
        crate::control::PdMode::Pps => "pps",
    });
    buf.push('"');
    let saved_target_mv = if matches!(saved.mode, crate::control::PdMode::Fixed) {
        let derived = crate::pd_fixed_target_mv(saved, Some(&status));
        if derived != saved.target_mv {
            derived
        } else {
            saved.target_mv
        }
    } else {
        saved.target_mv
    };
    let _ = core::write!(
        buf,
        ",\"fixed_object_pos\":{},\"pps_object_pos\":{},\"target_mv\":{},\"pps_target_mv\":{},\"i_req_ma\":{}",
        saved.fixed_object_pos,
        saved.pps_object_pos,
        saved_target_mv,
        saved.pps_target_mv,
        saved.i_req_ma
    );
    buf.push('}');

    // Apply state (best-effort snapshot).
    buf.push_str(",\"apply\":{");
    buf.push_str("\"pending\":");
    buf.push_str(if ack_pending { "true" } else { "false" });
    if last_code != 0 {
        buf.push_str(",\"last\":{");
        buf.push_str("\"code\":\"");
        buf.push_str(match last_code {
            1 => "ok",
            2 => "nack",
            3 => "timeout",
            4 => "persist_fail",
            _ => "failed",
        });
        buf.push('"');
        let _ = core::write!(buf, ",\"at_ms\":{}", last_ms);
        buf.push('}');
    }
    buf.push('}');

    buf.push('}');
    Ok(())
}

struct PdUpdateRequest {
    mode: Option<control::PdMode>,
    object_pos: Option<u8>,
    target_mv: Option<u32>,
    i_req_ma: Option<u32>,
    allow_extended_voltage: Option<bool>,
}

fn find_live_fixed_pdo(
    status: &loadlynx_protocol::PdStatus,
    object_pos: u8,
) -> Option<loadlynx_protocol::FixedPdo> {
    status
        .fixed_pdos
        .iter()
        .enumerate()
        .find(|(idx, pdo)| {
            let effective = if pdo.pos != 0 {
                pdo.pos
            } else {
                (idx + 1) as u8
            };
            effective == object_pos
        })
        .map(|(_idx, pdo)| *pdo)
}

fn find_live_pps_pdo(
    status: &loadlynx_protocol::PdStatus,
    object_pos: u8,
) -> Option<loadlynx_protocol::PpsPdo> {
    status
        .pps_pdos
        .iter()
        .enumerate()
        .find(|(idx, pdo)| {
            let effective = if pdo.pos != 0 {
                pdo.pos
            } else {
                (idx + 1) as u8
            };
            effective == object_pos
        })
        .map(|(_idx, pdo)| *pdo)
}

fn parse_pd_update_json(body: &str) -> Result<PdUpdateRequest, &'static str> {
    fn parse_u32_field(body: &str, key: &str) -> Result<Option<u32>, &'static str> {
        let Some(idx) = body.find(key) else {
            return Ok(None);
        };
        let Some(colon_idx) = body[idx..].find(':') else {
            return Err("malformed numeric field");
        };
        let mut value_str = body[idx + colon_idx + 1..].trim_start();
        let mut end = 0usize;
        for ch in value_str.chars() {
            if ch.is_ascii_digit() {
                end += ch.len_utf8();
            } else {
                break;
            }
        }
        if end == 0 {
            return Err("numeric field must be an integer");
        }
        value_str = &value_str[..end];
        value_str
            .parse::<u32>()
            .map(Some)
            .map_err(|_| "invalid integer")
    }

    fn parse_bool_field(body: &str, key: &str) -> Result<Option<bool>, &'static str> {
        let Some(idx) = body.find(key) else {
            return Ok(None);
        };
        let Some(colon_idx) = body[idx..].find(':') else {
            return Err("malformed boolean field");
        };
        let value_str = body[idx + colon_idx + 1..].trim_start();
        if value_str.starts_with("true") {
            Ok(Some(true))
        } else if value_str.starts_with("false") {
            Ok(Some(false))
        } else {
            Err("boolean field must be true or false")
        }
    }

    let mode = if let Some(idx) = body.find("\"mode\"") {
        let colon_idx = body[idx..].find(':').ok_or("malformed mode field")?;
        let mut value_str = body[idx + colon_idx + 1..].trim_start();
        if !value_str.starts_with('"') {
            return Err("mode must be a string");
        }
        value_str = &value_str[1..];
        let end = value_str.find('"').ok_or("malformed mode string")?;
        let raw = &value_str[..end];
        Some(match raw {
            "fixed" => control::PdMode::Fixed,
            "pps" => control::PdMode::Pps,
            _ => return Err("mode must be \"fixed\" or \"pps\""),
        })
    } else {
        None
    };

    let object_pos =
        parse_u32_field(body, "\"object_pos\"")?.map(|value| value.min(u8::MAX as u32) as u8);
    let i_req_ma = parse_u32_field(body, "\"i_req_ma\"")?;
    let target_mv = parse_u32_field(body, "\"target_mv\"")?;
    let allow_extended_voltage = parse_bool_field(body, "\"allow_extended_voltage\"")?;

    Ok(PdUpdateRequest {
        mode,
        object_pos,
        target_mv,
        i_req_ma,
        allow_extended_voltage,
    })
}

/// Handle `PUT/POST /api/v1/pd`: update saved PD config, persist to EEPROM, and trigger apply.
async fn handle_pd_update(
    body_in: &str,
    body_out: &mut String,
    control_mutex: &'static ControlMutex,
    telemetry: &'static TelemetryMutex,
    eeprom: &'static EepromMutex,
) -> Result<(), &'static str> {
    let parsed = match parse_pd_update_json(body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    let updates_saved_cfg = parsed.mode.is_some()
        || parsed.object_pos.is_some()
        || parsed.i_req_ma.is_some()
        || parsed.target_mv.is_some();
    if !updates_saved_cfg && parsed.allow_extended_voltage.is_none() {
        write_error_body(
            body_out,
            "INVALID_REQUEST",
            "request must update saved PD fields or allow_extended_voltage",
            false,
            None,
        );
        return Err("400 Bad Request");
    }

    // Requests that update `saved` still require an active digital<->analog link plus live
    // PD_STATUS so we can validate against the current partner. Gate-only updates must be allowed
    // offline so callers can lock the device back to Safe5V even if the analog board is
    // disconnected.
    if updates_saved_cfg {
        let link_up = LINK_UP.load(Ordering::Relaxed);
        if !link_up {
            write_error_body(body_out, "LINK_DOWN", "UART link is down", true, None);
            return Err("503 Service Unavailable");
        }

        let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
        match analog_state {
            AnalogState::Faulted => {
                write_error_body(
                    body_out,
                    "ANALOG_FAULTED",
                    "analog board is faulted",
                    false,
                    None,
                );
                return Err("409 Conflict");
            }
            AnalogState::Offline => {
                write_error_body(body_out, "LINK_DOWN", "analog board is offline", true, None);
                return Err("503 Service Unavailable");
            }
            AnalogState::MeasurementInvalid | AnalogState::CalMissing | AnalogState::Ready => {}
        }
    }

    let status = if updates_saved_cfg {
        let guard = telemetry.lock().await;
        guard
            .last_pd_status
            .clone()
            .filter(|status| status.attached)
    } else {
        None
    };

    // Serialize PD updates under the control lock so UI + HTTP cannot race and stomp the EEPROM
    // blob with stale snapshots.
    let mut ctrl = control_mutex.lock().await;
    let mut cfg = ctrl.pd_saved;
    let mut allow_extended_voltage = ctrl.allow_extended_voltage;
    let prev_cfg = cfg;
    let prev_allow_extended_voltage = allow_extended_voltage;

    if updates_saved_cfg {
        let mode = parsed.mode.ok_or_else(|| {
            write_error_body(
                body_out,
                "INVALID_REQUEST",
                "missing field mode",
                false,
                None,
            );
            "400 Bad Request"
        })?;
        let object_pos = parsed.object_pos.ok_or_else(|| {
            write_error_body(
                body_out,
                "INVALID_REQUEST",
                "missing field object_pos",
                false,
                None,
            );
            "400 Bad Request"
        })?;
        let i_req_ma = parsed.i_req_ma.ok_or_else(|| {
            write_error_body(
                body_out,
                "INVALID_REQUEST",
                "missing field i_req_ma",
                false,
                None,
            );
            "400 Bad Request"
        })?;

        if object_pos == 0 {
            write_error_body(
                body_out,
                "INVALID_REQUEST",
                "object_pos must be >= 1",
                false,
                None,
            );
            return Err("400 Bad Request");
        }
        if object_pos > control::MAX_PD_OBJECT_POS {
            let details = format!(
                r#"{{"object_pos":{},"max_object_pos":{}}}"#,
                object_pos,
                control::MAX_PD_OBJECT_POS
            );
            write_error_body(
                body_out,
                "LIMIT_VIOLATION",
                "object_pos exceeds supported PD object position range",
                false,
                Some(&details),
            );
            return Err("422 Unprocessable Entity");
        }
        if i_req_ma < 50 {
            write_error_body(
                body_out,
                "LIMIT_VIOLATION",
                "i_req_ma must be >= 50",
                false,
                None,
            );
            return Err("422 Unprocessable Entity");
        }

        cfg.mode = mode;
        cfg.i_req_ma = i_req_ma;
        match mode {
            control::PdMode::Fixed => {
                if let Some(status) = status.as_ref() {
                    if let Some(pdo) = find_live_fixed_pdo(status, object_pos) {
                        if pdo.mv > control::MAX_SUPPORTED_FIXED_TARGET_MV {
                            let details = format!(
                                r#"{{"object_pos":{},"target_mv":{},"max_supported_fixed_mv":{}}}"#,
                                object_pos,
                                pdo.mv,
                                control::MAX_SUPPORTED_FIXED_TARGET_MV
                            );
                            write_error_body(
                                body_out,
                                "LIMIT_VIOLATION",
                                "selected fixed PDO exceeds supported voltage range",
                                false,
                                Some(&details),
                            );
                            return Err("422 Unprocessable Entity");
                        }
                        if i_req_ma > pdo.max_ma {
                            let details = format!(
                                r#"{{"i_req_ma":{},"max_ma":{},"object_pos":{}}}"#,
                                i_req_ma, pdo.max_ma, object_pos
                            );
                            write_error_body(
                                body_out,
                                "LIMIT_VIOLATION",
                                "i_req_ma exceeds PDO Imax",
                                false,
                                Some(&details),
                            );
                            return Err("422 Unprocessable Entity");
                        }
                        cfg.fixed_object_pos = object_pos;
                        cfg.target_mv = pdo.mv;
                    } else {
                        let details = format!(r#"{{"object_pos":{}}}"#, object_pos);
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "selected PDO not present in capabilities",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    }
                } else {
                    let target_mv = parsed.target_mv.ok_or_else(|| {
                        write_error_body(
                            body_out,
                            "NOT_ATTACHED",
                            "target_mv is required when PD is detached",
                            true,
                            None,
                        );
                        "409 Conflict"
                    })?;
                    if !(control::PdConfig::MIN_AUGMENTED_TARGET_MV
                        ..=control::MAX_SUPPORTED_FIXED_TARGET_MV)
                        .contains(&target_mv)
                    {
                        let details = format!(
                            r#"{{"object_pos":{},"target_mv":{},"min_mv":{},"max_supported_fixed_mv":{}}}"#,
                            object_pos,
                            target_mv,
                            control::PdConfig::MIN_AUGMENTED_TARGET_MV,
                            control::MAX_SUPPORTED_FIXED_TARGET_MV
                        );
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "selected fixed PDO exceeds supported voltage range",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    }
                    if i_req_ma > TARGET_I_MAX_MA as u32 {
                        let details = format!(
                            r#"{{"i_req_ma":{},"max_ma":{},"object_pos":{}}}"#,
                            i_req_ma, TARGET_I_MAX_MA, object_pos
                        );
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "i_req_ma exceeds offline fixed restore limit",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    }
                    cfg.fixed_object_pos = object_pos;
                    cfg.target_mv = target_mv;
                }
            }
            control::PdMode::Pps => {
                let target_mv = parsed.target_mv.ok_or_else(|| {
                    write_error_body(
                        body_out,
                        "INVALID_REQUEST",
                        "missing field target_mv for PPS",
                        false,
                        None,
                    );
                    "400 Bad Request"
                })?;
                if let Some(status) = status.as_ref() {
                    let Some(apdo) = find_live_pps_pdo(status, object_pos) else {
                        let details = format!(r#"{{"object_pos":{}}}"#, object_pos);
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "selected APDO not present in capabilities",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    };
                    if target_mv < apdo.min_mv || target_mv > apdo.max_mv {
                        let details = format!(
                            r#"{{"target_mv":{},"min_mv":{},"max_mv":{},"object_pos":{}}}"#,
                            target_mv, apdo.min_mv, apdo.max_mv, object_pos
                        );
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "target_mv out of APDO range",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    }
                    if i_req_ma > apdo.max_ma {
                        let details = format!(
                            r#"{{"i_req_ma":{},"max_ma":{},"object_pos":{}}}"#,
                            i_req_ma, apdo.max_ma, object_pos
                        );
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "i_req_ma exceeds APDO Imax",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    }
                } else {
                    if !((control::PdConfig::MIN_AUGMENTED_TARGET_MV
                        ..=control::PdConfig::MAX_PPS_TARGET_MV)
                        .contains(&target_mv))
                    {
                        let details = format!(
                            r#"{{"target_mv":{},"min_mv":{},"max_mv":{},"object_pos":{}}}"#,
                            target_mv,
                            control::PdConfig::MIN_AUGMENTED_TARGET_MV,
                            control::PdConfig::MAX_PPS_TARGET_MV,
                            object_pos
                        );
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "target_mv out of PPS restore range",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    }
                    if i_req_ma > TARGET_I_MAX_MA as u32 {
                        let details = format!(
                            r#"{{"i_req_ma":{},"max_ma":{},"object_pos":{}}}"#,
                            i_req_ma, TARGET_I_MAX_MA, object_pos
                        );
                        write_error_body(
                            body_out,
                            "LIMIT_VIOLATION",
                            "i_req_ma exceeds offline PPS restore limit",
                            false,
                            Some(&details),
                        );
                        return Err("422 Unprocessable Entity");
                    }
                }
                cfg.pps_object_pos = object_pos;
                cfg.target_mv = target_mv;
                cfg.pps_target_mv = target_mv;
            }
        }
    }

    if let Some(value) = parsed.allow_extended_voltage {
        allow_extended_voltage = value;
    }

    let saved_changed = cfg != prev_cfg;
    let changed = saved_changed || allow_extended_voltage != prev_allow_extended_voltage;
    if changed {
        let blob = control::encode_pd_blob(&cfg, allow_extended_voltage);
        let res = {
            let mut ep = eeprom.lock().await;
            ep.write_pd_blob(&blob).await
        };
        if let Err(_err) = res {
            write_error_body(body_out, "UNAVAILABLE", "EEPROM write failed", true, None);
            crate::PD_LAST_RESULT_CODE.store(4, Ordering::Relaxed);
            crate::PD_LAST_RESULT_MS.store(now_ms32(), Ordering::Relaxed);
            return Err("503 Service Unavailable");
        }

        ctrl.pd_saved = cfg;
        ctrl.allow_extended_voltage = allow_extended_voltage;
        if saved_changed && ctrl.ui_view == crate::control::UiView::PdSettings {
            ctrl.pd_draft = cfg;
        }
        bump_control_rev();
        drop(ctrl);
    } else {
        drop(ctrl);
    }

    if !allow_extended_voltage {
        crate::clear_pd_extended_voltage_failure();
    }

    // Persisted PD updates apply immediately, but live renegotiation still requires a fresh
    // PD session snapshot and an active digital<->analog link.
    let attached_now = LINK_UP.load(Ordering::Relaxed) && {
        let guard = telemetry.lock().await;
        guard
            .last_pd_status
            .as_ref()
            .map(|status| status.attached)
            .unwrap_or(false)
    };
    if attached_now {
        let now = now_ms32();
        if !allow_extended_voltage {
            crate::clear_pd_extended_voltage_failure();
        }
        crate::start_pd_extended_voltage_retry_window(now);
        crate::PD_UI_APPLY_MS.store(now, Ordering::Relaxed);
        let effective = control::PdConfig::effective(cfg, allow_extended_voltage);
        let allows_non_safe5v = effective.allows_non_safe5v();
        let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
        let may_force_send = !allow_extended_voltage
            || !allows_non_safe5v
            || !matches!(analog_state, AnalogState::Faulted | AnalogState::Offline);
        if may_force_send {
            crate::PD_FORCE_SEND.store(true, Ordering::Release);
        }
    }

    match render_pd_view_json(body_out, control_mutex, telemetry).await {
        Ok(()) => Ok(()),
        Err(_err) if !updates_saved_cfg => {
            // Best-effort: allow gate-only updates even when GET /api/v1/pd is currently
            // unavailable (e.g. LINK_DOWN). Return a detached view so the caller gets a stable
            // confirmation payload.
            let (saved, allow_extended_voltage) = {
                let guard = control_mutex.lock().await;
                (guard.pd_saved, guard.allow_extended_voltage)
            };
            let ack_pending = crate::PD_REQ_ACK_PENDING.load(Ordering::Relaxed);
            let last_code = crate::PD_LAST_RESULT_CODE.load(Ordering::Relaxed);
            let last_ms = crate::PD_LAST_RESULT_MS.load(Ordering::Relaxed);

            body_out.clear();
            body_out.push('{');
            body_out.push_str("\"attached\":false");
            body_out.push_str(",\"contract_mv\":null");
            body_out.push_str(",\"contract_ma\":null");
            body_out.push_str(",\"fixed_pdos\":[]");
            body_out.push_str(",\"pps_pdos\":[]");
            body_out.push_str(",\"epr_active\":false");
            body_out.push_str(",\"epr_avs_pdos\":[]");
            body_out.push_str(",\"allow_extended_voltage\":");
            body_out.push_str(if allow_extended_voltage {
                "true"
            } else {
                "false"
            });

            body_out.push_str(",\"saved\":{");
            body_out.push_str("\"mode\":\"");
            body_out.push_str(match saved.mode {
                crate::control::PdMode::Fixed => "fixed",
                crate::control::PdMode::Pps => "pps",
            });
            body_out.push('"');
            let _ = core::write!(
                body_out,
                ",\"fixed_object_pos\":{},\"pps_object_pos\":{},\"target_mv\":{},\"pps_target_mv\":{},\"i_req_ma\":{}",
                saved.fixed_object_pos,
                saved.pps_object_pos,
                saved.target_mv,
                saved.pps_target_mv,
                saved.i_req_ma
            );
            body_out.push('}');

            body_out.push_str(",\"apply\":{");
            body_out.push_str("\"pending\":");
            body_out.push_str(if ack_pending { "true" } else { "false" });
            if last_code != 0 {
                body_out.push_str(",\"last\":{");
                body_out.push_str("\"code\":\"");
                body_out.push_str(match last_code {
                    1 => "ok",
                    2 => "nack",
                    3 => "timeout",
                    4 => "persist_fail",
                    _ => "failed",
                });
                body_out.push('"');
                let _ = core::write!(body_out, ",\"at_ms\":{}", last_ms);
                body_out.push('}');
            }
            body_out.push('}');

            body_out.push('}');
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_fixed_lookup_requires_real_capability() {
        let mut status = PdStatus {
            attached: true,
            epr_capable: true,
            ..PdStatus::default()
        };
        let _ = status.fixed_pdos.push(loadlynx_protocol::FixedPdo {
            pos: 1,
            mv: 5_000,
            max_ma: 3_000,
        });

        assert_eq!(
            find_live_fixed_pdo(&status, control::EPR_FIXED_28V_OBJECT_POS),
            None
        );
    }

    #[test]
    fn live_fixed_lookup_uses_index_when_protocol_pos_is_missing() {
        let mut status = PdStatus {
            attached: true,
            ..PdStatus::default()
        };
        let _ = status.fixed_pdos.push(loadlynx_protocol::FixedPdo {
            pos: 0,
            mv: 5_000,
            max_ma: 3_000,
        });
        let _ = status.fixed_pdos.push(loadlynx_protocol::FixedPdo {
            pos: 0,
            mv: 9_000,
            max_ma: 3_000,
        });

        assert_eq!(
            find_live_fixed_pdo(&status, 2).map(|pdo| pdo.mv),
            Some(9_000)
        );
    }

    #[test]
    fn commit_verification_accepts_the_profile_applied_to_ram() {
        let mut candidate = calfmt::ActiveProfile::factory_default(calfmt::DIGITAL_HW_REV);
        candidate.source = ProfileSource::UserCalibrated;
        candidate.current_ch1[1].meas_physical = 4_730;
        let blob = calfmt::serialize_profile(&candidate);

        assert!(serialized_profile_matches(&blob, &candidate));
    }

    #[test]
    fn commit_verification_rejects_corrupted_eeprom_readback() {
        let mut candidate = calfmt::ActiveProfile::factory_default(calfmt::DIGITAL_HW_REV);
        candidate.source = ProfileSource::UserCalibrated;
        let mut blob = calfmt::serialize_profile(&candidate);
        blob[32] ^= 0x01;

        assert!(!serialized_profile_matches(&blob, &candidate));
    }
}

struct CcUpdateRequest {
    enable: bool,
    target_i_ma: i32,
}

fn parse_cc_update_json(body: &str) -> Result<CcUpdateRequest, &'static str> {
    let mut enable: Option<bool> = None;
    let mut target_i_ma: Option<i32> = None;

    // Very small hand-written JSON parser: looks for `"enable"` and
    // `"target_i_ma"` keys and extracts their values. This keeps the firmware
    // free from heavy JSON dependencies.
    if let Some(idx) = body.find("\"enable\"")
        && let Some(colon_idx) = body[idx..].find(':')
    {
        let value_str = body[idx + colon_idx + 1..].trim_start();
        if value_str.starts_with("true") {
            enable = Some(true);
        } else if value_str.starts_with("false") {
            enable = Some(false);
        } else {
            return Err("enable must be true or false");
        }
    }

    if let Some(idx) = body.find("\"target_i_ma\"")
        && let Some(colon_idx) = body[idx..].find(':')
    {
        let mut value_str = body[idx + colon_idx + 1..].trim_start();
        // Strip leading sign/digits until we hit a delimiter.
        let mut end = 0usize;
        for ch in value_str.chars() {
            if ch == '-' || ch.is_ascii_digit() {
                end += ch.len_utf8();
            } else {
                break;
            }
        }
        value_str = &value_str[..end];
        match value_str.parse::<i32>() {
            Ok(v) => target_i_ma = Some(v),
            Err(_) => return Err("target_i_ma must be an integer"),
        }
    }

    let enable = enable.ok_or("missing field enable")?;
    let target_i_ma = target_i_ma.ok_or("missing field target_i_ma")?;

    Ok(CcUpdateRequest {
        enable,
        target_i_ma,
    })
}

struct SoftResetRequest<'a> {
    reason_str: &'a str,
    reason: SoftResetReason,
}

fn parse_soft_reset_json(body: &str) -> Result<SoftResetRequest<'_>, &'static str> {
    // Very small hand-written JSON parser: looks for a `"reason"` string field
    // and maps it onto the SoftResetReason enum. This keeps the firmware free
    // from heavy JSON dependencies.
    let idx = body.find("\"reason\"").ok_or("missing field reason")?;
    let colon_idx = body[idx..].find(':').ok_or("malformed reason field")?;
    let mut value_str = body[idx + colon_idx + 1..].trim_start();
    if !value_str.starts_with('"') {
        return Err("reason must be a string");
    }
    value_str = &value_str[1..];
    let end = value_str.find('"').ok_or("reason must be a string")?;
    let reason_str = &value_str[..end];

    let reason = match reason_str {
        "manual" => SoftResetReason::Manual,
        "firmware_update" => SoftResetReason::FirmwareUpdate,
        "ui_recover" => SoftResetReason::UiRecover,
        "link_recover" => SoftResetReason::LinkRecover,
        _ => {
            return Err(
                "reason must be one of \"manual\", \"firmware_update\", \"ui_recover\", \"link_recover\"",
            );
        }
    };

    Ok(SoftResetRequest { reason_str, reason })
}

pub(crate) fn handle_soft_reset_http(
    body_in: &str,
    body_out: &mut String,
) -> Result<(), &'static str> {
    let parsed = match parse_soft_reset_json(body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    // Require the UART link to be up and at least one valid FastStatus frame.
    let link_up = LINK_UP.load(Ordering::Relaxed);
    let fast_ok = FAST_STATUS_OK_COUNT.load(Ordering::Relaxed);
    let last_good = LAST_GOOD_FRAME_MS.load(Ordering::Relaxed);
    let now = now_ms32();
    let age_ms = if last_good == 0 {
        u32::MAX
    } else {
        now.wrapping_sub(last_good)
    };

    if !link_up || fast_ok == 0 {
        let details = format!(
            r#"{{"last_frame_age_ms":{},"fast_status_ok_count":{}}}"#,
            age_ms, fast_ok
        );
        write_error_body(
            body_out,
            "LINK_DOWN",
            "UART link is down or no FastStatus frames received",
            true,
            Some(&details),
        );
        return Err("503 Service Unavailable");
    }

    if !HELLO_SEEN.load(Ordering::Relaxed) {
        let details = format!(
            r#"{{"last_frame_age_ms":{},"fast_status_ok_count":{}}}"#,
            age_ms, fast_ok
        );
        write_error_body(
            body_out,
            "UNAVAILABLE",
            "analog HELLO not yet observed; soft reset not available",
            true,
            Some(&details),
        );
        return Err("503 Service Unavailable");
    }

    let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
    if matches!(analog_state, AnalogState::Offline) {
        write_error_body(body_out, "LINK_DOWN", "analog board is offline", true, None);
        return Err("503 Service Unavailable");
    }

    if let Err(_err) = crate::enqueue_soft_reset(parsed.reason) {
        write_error_body(
            body_out,
            "UNAVAILABLE",
            "soft reset queue is full; try again later",
            true,
            None,
        );
        return Err("503 Service Unavailable");
    }

    body_out.clear();
    body_out.push('{');
    body_out.push_str("\"accepted\":true,\"reason\":\"");
    write_json_string_escaped(body_out, parsed.reason_str);
    body_out.push_str("\"}");

    Ok(())
}

fn ensure_calibration_api_available(body_out: &mut String) -> Result<(), &'static str> {
    let link_up = LINK_UP.load(Ordering::Relaxed);
    if !link_up {
        write_error_body(body_out, "LINK_DOWN", "UART link is down", true, None);
        return Err("503 Service Unavailable");
    }

    let analog_state = AnalogState::from_u8(crate::ANALOG_STATE.load(Ordering::Relaxed));
    match analog_state {
        AnalogState::Faulted => {
            write_error_body(
                body_out,
                "ANALOG_FAULTED",
                "analog board is faulted",
                false,
                None,
            );
            Err("409 Conflict")
        }
        AnalogState::Offline => {
            write_error_body(body_out, "LINK_DOWN", "analog board is offline", true, None);
            Err("503 Service Unavailable")
        }
        AnalogState::CalMissing | AnalogState::MeasurementInvalid | AnalogState::Ready => Ok(()),
    }
}

pub(crate) async fn render_calibration_profile_json(
    body_out: &mut String,
    calibration: &'static CalibrationMutex,
) -> Result<(), &'static str> {
    let guard = calibration.lock().await;
    let profile = &guard.profile;

    body_out.clear();
    body_out.push('{');

    body_out.push_str("\"active\":{");
    body_out.push_str("\"source\":\"");
    match profile.source {
        ProfileSource::FactoryDefault => body_out.push_str("factory-default"),
        ProfileSource::UserCalibrated => body_out.push_str("user-calibrated"),
    }
    body_out.push_str("\",\"fmt_version\":");
    let _ = core::write!(body_out, "{}", profile.fmt_version);
    body_out.push_str(",\"hw_rev\":");
    let _ = core::write!(body_out, "{}", profile.hw_rev);
    body_out.push_str("},");
    body_out.push_str("\"persistence\":{\"status\":\"");
    body_out.push_str(guard.persistence_status.as_str());
    body_out.push_str("\"},");

    // current_ch1_points
    body_out.push_str("\"current_ch1_points\":[");
    for (idx, p) in profile.current_ch1.iter().enumerate() {
        if idx != 0 {
            body_out.push(',');
        }
        body_out.push('{');
        let _ = core::write!(
            body_out,
            "\"raw_100uv\":{},\"raw_dac_code\":{},\"meas_ma\":{}",
            p.raw_100uv,
            p.raw_dac_code,
            p.meas_physical
        );
        body_out.push('}');
    }
    body_out.push_str("],");

    // current_ch2_points
    body_out.push_str("\"current_ch2_points\":[");
    for (idx, p) in profile.current_ch2.iter().enumerate() {
        if idx != 0 {
            body_out.push(',');
        }
        body_out.push('{');
        let _ = core::write!(
            body_out,
            "\"raw_100uv\":{},\"raw_dac_code\":{},\"meas_ma\":{}",
            p.raw_100uv,
            p.raw_dac_code,
            p.meas_physical
        );
        body_out.push('}');
    }
    body_out.push_str("],");

    // v_local_points
    body_out.push_str("\"v_local_points\":[");
    for (idx, p) in profile.v_local.iter().enumerate() {
        if idx != 0 {
            body_out.push(',');
        }
        body_out.push('{');
        let _ = core::write!(
            body_out,
            "\"raw_100uv\":{},\"meas_mv\":{}",
            p.raw_100uv,
            p.meas_physical
        );
        body_out.push('}');
    }
    body_out.push_str("],");

    // v_remote_points
    body_out.push_str("\"v_remote_points\":[");
    for (idx, p) in profile.v_remote.iter().enumerate() {
        if idx != 0 {
            body_out.push(',');
        }
        body_out.push('{');
        let _ = core::write!(
            body_out,
            "\"raw_100uv\":{},\"meas_mv\":{}",
            p.raw_100uv,
            p.meas_physical
        );
        body_out.push('}');
    }
    body_out.push_str("]}");

    Ok(())
}

fn parse_string_field<'a>(body: &'a str, key: &str) -> Result<&'a str, &'static str> {
    let needle = match key {
        "kind" => "\"kind\"",
        "points" => "\"points\"",
        _ => return Err("unsupported field"),
    };
    let idx = body.find(needle).ok_or("missing field kind")?;
    let colon = body[idx..].find(':').ok_or("malformed kind field")?;
    let mut s = body[idx + colon + 1..].trim_start();
    if !s.starts_with('"') {
        return Err("kind must be a string");
    }
    s = &s[1..];
    let end = s.find('"').ok_or("kind must be a string")?;
    Ok(&s[..end])
}

fn parse_i32_field(body: &str, key: &str) -> Result<i32, &'static str> {
    let needle = match key {
        "raw_100uv" => "\"raw_100uv\"",
        "raw_dac_code" => "\"raw_dac_code\"",
        "meas_ma" => "\"meas_ma\"",
        "meas_mv" => "\"meas_mv\"",
        _ => return Err("unsupported field"),
    };
    let idx = body.find(needle).ok_or("missing point field")?;
    let colon = body[idx..].find(':').ok_or("malformed point field")?;
    let mut s = body[idx + colon + 1..].trim_start();
    let mut end = 0usize;
    for ch in s.chars() {
        if ch == '-' || ch.is_ascii_digit() {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return Err("point field must be an integer");
    }
    s = &s[..end];
    s.parse::<i32>()
        .map_err(|_| "point field must be an integer")
}

fn parse_curve_kind(kind: &str) -> Result<CurveKind, &'static str> {
    match kind {
        "current_ch1" => Ok(CurveKind::CurrentCh1),
        "current_ch2" => Ok(CurveKind::CurrentCh2),
        "v_local" => Ok(CurveKind::VLocal),
        "v_remote" => Ok(CurveKind::VRemote),
        _ => Err("kind must be one of \"current_ch1\", \"current_ch2\", \"v_local\", \"v_remote\""),
    }
}

fn parse_reset_kind(kind: &str) -> Result<Option<CurveKind>, &'static str> {
    if kind == "all" {
        return Ok(None);
    }
    parse_curve_kind(kind).map(Some)
}

fn parse_cal_mode_kind(kind: &str) -> Result<CalKind, &'static str> {
    match kind {
        "off" => Ok(CalKind::Off),
        "voltage" => Ok(CalKind::Voltage),
        "current_ch1" => Ok(CalKind::CurrentCh1),
        "current_ch2" => Ok(CalKind::CurrentCh2),
        _ => Err("kind must be one of \"off\", \"voltage\", \"current_ch1\", \"current_ch2\""),
    }
}

fn parse_points_array(body: &str) -> Result<&str, &'static str> {
    let idx = body.find("\"points\"").ok_or("missing field points")?;
    let colon = body[idx..].find(':').ok_or("malformed points field")?;
    let s = body[idx + colon + 1..].trim_start();
    if !s.starts_with('[') {
        return Err("points must be an array");
    }

    // Extract the full array contents while accounting for nested arrays
    // (compact point encoding: [[a,b,c],[d,e,f],...]).
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth = depth.checked_sub(1).ok_or("points must be an array")?;
                if depth == 0 {
                    // Return inside the outermost brackets.
                    return Ok(&s[1..i]);
                }
            }
            _ => {}
        }
    }

    Err("points must be an array")
}

fn representative_i16(values: &mut [i16]) -> i16 {
    if values.is_empty() {
        return 0;
    }

    // Mode (unique winner) if we have repeated samples; otherwise median.
    let mut max_count = 0usize;
    let mut winner: Option<i16> = None;
    let mut winner_tied = false;
    for i in 0..values.len() {
        let v = values[i];
        let mut count = 0usize;
        for u in values.iter().copied() {
            if u == v {
                count += 1;
            }
        }
        if count > max_count {
            max_count = count;
            winner = Some(v);
            winner_tied = false;
        } else if count == max_count && Some(v) != winner {
            winner_tied = true;
        }
    }
    if max_count > 1 && !winner_tied {
        return winner.unwrap_or(0);
    }

    // Insertion sort for median.
    for i in 1..values.len() {
        let key = values[i];
        let mut j = i;
        while j > 0 && values[j - 1] > key {
            values[j] = values[j - 1];
            j -= 1;
        }
        values[j] = key;
    }
    values[(values.len() - 1) / 2]
}

fn representative_u16(values: &mut [u16]) -> u16 {
    if values.is_empty() {
        return 0;
    }

    let mut max_count = 0usize;
    let mut winner: Option<u16> = None;
    let mut winner_tied = false;
    for i in 0..values.len() {
        let v = values[i];
        let mut count = 0usize;
        for u in values.iter().copied() {
            if u == v {
                count += 1;
            }
        }
        if count > max_count {
            max_count = count;
            winner = Some(v);
            winner_tied = false;
        } else if count == max_count && Some(v) != winner {
            winner_tied = true;
        }
    }
    if max_count > 1 && !winner_tied {
        return winner.unwrap_or(0);
    }

    for i in 1..values.len() {
        let key = values[i];
        let mut j = i;
        while j > 0 && values[j - 1] > key {
            values[j] = values[j - 1];
            j -= 1;
        }
        values[j] = key;
    }
    values[(values.len() - 1) / 2]
}

fn representative_i32(values: &mut [i32]) -> i32 {
    if values.is_empty() {
        return 0;
    }

    let mut max_count = 0usize;
    let mut winner: Option<i32> = None;
    let mut winner_tied = false;
    for i in 0..values.len() {
        let v = values[i];
        let mut count = 0usize;
        for u in values.iter().copied() {
            if u == v {
                count += 1;
            }
        }
        if count > max_count {
            max_count = count;
            winner = Some(v);
            winner_tied = false;
        } else if count == max_count && Some(v) != winner {
            winner_tied = true;
        }
    }
    if max_count > 1 && !winner_tied {
        return winner.unwrap_or(0);
    }

    for i in 1..values.len() {
        let key = values[i];
        let mut j = i;
        while j > 0 && values[j - 1] > key {
            values[j] = values[j - 1];
            j -= 1;
        }
        values[j] = key;
    }
    values[(values.len() - 1) / 2]
}

fn parse_points_for_kind(kind: CurveKind, body: &str) -> Result<Vec<CalPoint, 24>, &'static str> {
    let arr = parse_points_array(body)?;
    let mut out: Vec<CalPoint, 24> = Vec::new();

    let mut rest = arr.trim_start();
    if rest.starts_with('{') {
        return Err(match kind {
            CurveKind::CurrentCh1 | CurveKind::CurrentCh2 => {
                "points must be encoded as [[raw_100uv, raw_dac_code, meas_ma], ...]"
            }
            CurveKind::VLocal | CurveKind::VRemote => {
                "points must be encoded as [[raw_100uv, meas_mv], ...]"
            }
        });
    }

    if rest.starts_with('[') {
        // Compact tuple encoding:
        // - voltage: [[raw_100uv, meas_mv], ...]
        // - current: [[raw_100uv, raw_dac_code, meas_ma], ...]
        while let Some(start) = rest.find('[') {
            rest = &rest[start + 1..];
            let end = rest.find(']').ok_or("malformed points array")?;
            let tuple = rest[..end].trim();
            rest = &rest[end + 1..];

            if tuple.is_empty() {
                continue;
            }

            let mut values = [0i32; 3];
            let mut n = 0usize;
            let mut s = tuple;
            loop {
                s = s.trim_start();
                if s.is_empty() {
                    break;
                }
                if n >= values.len() {
                    return Err("point tuple is too long");
                }

                let mut end_digits = 0usize;
                for ch in s.chars() {
                    if ch == '-' || ch.is_ascii_digit() {
                        end_digits += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if end_digits == 0 {
                    return Err("point tuple must contain integers");
                }

                let value = s[..end_digits]
                    .parse::<i32>()
                    .map_err(|_| "point tuple must contain integers")?;
                values[n] = value;
                n += 1;

                s = s[end_digits..].trim_start();
                if s.is_empty() {
                    break;
                }
                if let Some(next) = s.strip_prefix(',') {
                    s = next;
                    continue;
                }
                return Err("malformed point tuple");
            }

            let raw_100uv_i32 = values[0];
            if raw_100uv_i32 < i16::MIN as i32 || raw_100uv_i32 > i16::MAX as i32 {
                return Err("raw_100uv out of range for i16");
            }
            let raw_100uv = raw_100uv_i32 as i16;

            let (raw_dac_code, meas_physical) = match kind {
                CurveKind::CurrentCh1 | CurveKind::CurrentCh2 => {
                    if n != 3 {
                        return Err(
                            "current point tuple must be [raw_100uv, raw_dac_code, meas_ma]",
                        );
                    }
                    let dac_i32 = values[1];
                    if dac_i32 < 0 || dac_i32 > u16::MAX as i32 {
                        return Err("raw_dac_code out of range for u16");
                    }
                    (dac_i32 as u16, values[2])
                }
                CurveKind::VLocal | CurveKind::VRemote => {
                    if n != 2 {
                        return Err("voltage point tuple must be [raw_100uv, meas_mv]");
                    }
                    (0u16, values[1])
                }
            };

            if out
                .push(CalPoint {
                    raw_100uv,
                    raw_dac_code,
                    meas_physical,
                })
                .is_err()
            {
                return Err("too many points (max 24)");
            }
        }
    } else if !rest.is_empty() {
        return Err(match kind {
            CurveKind::CurrentCh1 | CurveKind::CurrentCh2 => {
                "points must be encoded as [[raw_100uv, raw_dac_code, meas_ma], ...]"
            }
            CurveKind::VLocal | CurveKind::VRemote => {
                "points must be encoded as [[raw_100uv, meas_mv], ...]"
            }
        });
    }

    if out.is_empty() {
        return Err("points must contain 1..24 items");
    }

    // Cleanup policy (web UI mirrors this):
    // 1) Allow repeated samples for the same measured value; collapse by meas
    //    using mode/median on raw + dac (mode requires unique winner).
    // 2) Collapse duplicate raw points using mode/median on meas (+ dac).
    // 3) Enforce strictly increasing meas by dropping non-monotonic points
    //    after sorting by raw.

    // Sort by meas_physical to group duplicates.
    {
        let len = out.len();
        let slice = out.as_mut_slice();
        for i in 1..len {
            let key = slice[i];
            let mut j = i;
            while j > 0 && slice[j - 1].meas_physical > key.meas_physical {
                slice[j] = slice[j - 1];
                j -= 1;
            }
            slice[j] = key;
        }
    }

    let mut by_meas: Vec<CalPoint, 24> = Vec::new();
    let mut idx = 0usize;
    while idx < out.len() {
        let meas = out[idx].meas_physical;
        let mut raws = [0i16; 24];
        let mut dacs = [0u16; 24];
        let mut n = 0usize;
        while idx < out.len() && out[idx].meas_physical == meas {
            raws[n] = out[idx].raw_100uv;
            dacs[n] = out[idx].raw_dac_code;
            n += 1;
            idx += 1;
        }
        let raw_rep = representative_i16(&mut raws[..n]);
        let dac_rep = representative_u16(&mut dacs[..n]);
        let _ = by_meas.push(CalPoint {
            raw_100uv: raw_rep,
            raw_dac_code: dac_rep,
            meas_physical: meas,
        });
    }

    // Sort by raw_100uv to group duplicates.
    {
        let len = by_meas.len();
        let slice = by_meas.as_mut_slice();
        for i in 1..len {
            let key = slice[i];
            let mut j = i;
            while j > 0 && slice[j - 1].raw_100uv > key.raw_100uv {
                slice[j] = slice[j - 1];
                j -= 1;
            }
            slice[j] = key;
        }
    }

    let mut by_raw: Vec<CalPoint, 24> = Vec::new();
    let mut r = 0usize;
    while r < by_meas.len() {
        let raw = by_meas[r].raw_100uv;
        let mut meass = [0i32; 24];
        let mut dacs = [0u16; 24];
        let mut n = 0usize;
        while r < by_meas.len() && by_meas[r].raw_100uv == raw {
            meass[n] = by_meas[r].meas_physical;
            dacs[n] = by_meas[r].raw_dac_code;
            n += 1;
            r += 1;
        }
        let meas_rep = representative_i32(&mut meass[..n]);
        let dac_rep = representative_u16(&mut dacs[..n]);
        let _ = by_raw.push(CalPoint {
            raw_100uv: raw,
            raw_dac_code: dac_rep,
            meas_physical: meas_rep,
        });
    }

    // Enforce strictly increasing meas by dropping non-monotonic points.
    let mut cleaned: Vec<CalPoint, 24> = Vec::new();
    for p in by_raw.into_iter() {
        if let Some(last) = cleaned.last()
            && p.meas_physical <= last.meas_physical
        {
            continue;
        }
        let _ = cleaned.push(p);
    }

    if cleaned.is_empty() {
        return Err("points must contain 1..24 items");
    }
    Ok(cleaned)
}

pub(crate) async fn handle_calibration_apply(
    body_in: &str,
    body_out: &mut String,
    calibration: &'static CalibrationMutex,
) -> Result<CurveKind, &'static str> {
    ensure_calibration_api_available(body_out)?;

    let kind_s = match parse_string_field(body_in, "kind") {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };
    let kind = parse_curve_kind(kind_s).map_err(|msg| {
        write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
        "400 Bad Request"
    })?;

    let points = match parse_points_for_kind(kind, body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    {
        let mut guard = calibration.lock().await;
        *guard.profile.points_for_mut(kind) = points;
        // Apply is RAM-only (no EEPROM write), but the active profile is now user-supplied.
        guard.profile.source = ProfileSource::UserCalibrated;
        guard.profile.fmt_version = calfmt::CAL_FMT_VERSION_LATEST;
        guard.persistence_status = crate::CalibrationPersistenceStatus::RamOnly;
    }

    body_out.clear();
    body_out.push_str(r#"{"ok":true}"#);
    Ok(kind)
}

pub(crate) async fn handle_calibration_commit(
    body_in: &str,
    body_out: &mut String,
    calibration: &'static CalibrationMutex,
    eeprom: &'static EepromMutex,
) -> Result<CurveKind, &'static str> {
    ensure_calibration_api_available(body_out)?;

    let kind_s = match parse_string_field(body_in, "kind") {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };
    let kind = match parse_curve_kind(kind_s) {
        Ok(k) => k,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    let points = match parse_points_for_kind(kind, body_in) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    let candidate = {
        let guard = calibration.lock().await;
        let mut candidate = guard.profile.clone();
        *candidate.points_for_mut(kind) = points;
        candidate.source = ProfileSource::UserCalibrated;
        candidate.fmt_version = calfmt::CAL_FMT_VERSION_LATEST;
        candidate
    };
    let blob = calfmt::serialize_profile(&candidate);
    if !serialized_profile_matches(&blob, &candidate) {
        calibration.lock().await.persistence_status =
            crate::CalibrationPersistenceStatus::VerificationFailed;
        write_error_body(
            body_out,
            "UNAVAILABLE",
            "EEPROM candidate validation failed",
            true,
            None,
        );
        return Err("503 Service Unavailable");
    }

    let verified = {
        let mut ep = eeprom.lock().await;
        if ep.write_profile_blob(&blob).await.is_err() {
            calibration.lock().await.persistence_status =
                crate::CalibrationPersistenceStatus::WriteFailed;
            write_error_body(body_out, "UNAVAILABLE", "EEPROM write failed", true, None);
            return Err("503 Service Unavailable");
        }
        ep.verify_profile_blob(&blob).await.unwrap_or(false)
    };
    if !verified {
        calibration.lock().await.persistence_status =
            crate::CalibrationPersistenceStatus::VerificationFailed;
        write_error_body(
            body_out,
            "UNAVAILABLE",
            "EEPROM write verification failed",
            true,
            None,
        );
        return Err("503 Service Unavailable");
    }
    {
        let mut guard = calibration.lock().await;
        guard.profile = candidate;
        guard.persistence_status = crate::CalibrationPersistenceStatus::CommitVerified;
    }

    body_out.clear();
    body_out.push_str(r#"{"ok":true}"#);
    Ok(kind)
}

// The exact page-wise EEPROM comparison below proves that the stored bytes are
// the candidate. Parsing this separately proves those bytes carry a valid
// format/hardware revision/CRC and exactly the requested four-curve profile.
fn serialized_profile_matches(
    blob: &[u8; calfmt::EEPROM_PROFILE_LEN],
    candidate: &calfmt::ActiveProfile,
) -> bool {
    matches!(
        calfmt::deserialize_profile(blob, calfmt::DIGITAL_HW_REV),
        Ok(profile) if profile == *candidate
    )
}

fn profile_equals_factory(profile: &calfmt::ActiveProfile) -> bool {
    let factory = calfmt::ActiveProfile::factory_default(calfmt::DIGITAL_HW_REV);
    profile.fmt_version == factory.fmt_version
        && profile.hw_rev == factory.hw_rev
        && profile.current_ch1 == factory.current_ch1
        && profile.current_ch2 == factory.current_ch2
        && profile.v_local == factory.v_local
        && profile.v_remote == factory.v_remote
}

pub(crate) async fn handle_calibration_reset(
    body_in: &str,
    body_out: &mut String,
    calibration: &'static CalibrationMutex,
    eeprom: &'static EepromMutex,
) -> Result<Option<CurveKind>, &'static str> {
    ensure_calibration_api_available(body_out)?;

    let idx = body_in.find("\"kind\"").ok_or_else(|| {
        write_error_body(
            body_out,
            "INVALID_REQUEST",
            "missing field kind",
            false,
            None,
        );
        "400 Bad Request"
    })?;
    let colon = body_in[idx..].find(':').ok_or_else(|| {
        write_error_body(
            body_out,
            "INVALID_REQUEST",
            "malformed kind field",
            false,
            None,
        );
        "400 Bad Request"
    })?;
    let mut s = body_in[idx + colon + 1..].trim_start();
    if !s.starts_with('"') {
        write_error_body(
            body_out,
            "INVALID_REQUEST",
            "kind must be a string",
            false,
            None,
        );
        return Err("400 Bad Request");
    }
    s = &s[1..];
    let end = s.find('"').ok_or_else(|| {
        write_error_body(
            body_out,
            "INVALID_REQUEST",
            "kind must be a string",
            false,
            None,
        );
        "400 Bad Request"
    })?;
    let kind_s = &s[..end];

    let reset_kind = match parse_reset_kind(kind_s) {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };

    let factory = calfmt::ActiveProfile::factory_default(calfmt::DIGITAL_HW_REV);
    let (result_kind, candidate, should_clear) = if let Some(kind) = reset_kind {
        let guard = calibration.lock().await;
        let mut candidate = guard.profile.clone();
        let factory_curve = match kind {
            CurveKind::CurrentCh1 => factory.current_ch1.clone(),
            CurveKind::CurrentCh2 => factory.current_ch2.clone(),
            CurveKind::VLocal => factory.v_local.clone(),
            CurveKind::VRemote => factory.v_remote.clone(),
        };
        *candidate.points_for_mut(kind) = factory_curve;
        if profile_equals_factory(&candidate) {
            (None, factory.clone(), true)
        } else {
            candidate.source = ProfileSource::UserCalibrated;
            (Some(kind), candidate, false)
        }
    } else {
        (None, factory.clone(), true)
    };

    let verified = {
        let mut ep = eeprom.lock().await;
        if should_clear {
            ep.clear_profile_blob().await.is_ok()
                && ep.profile_blob_is_cleared().await.unwrap_or(false)
        } else {
            let blob = calfmt::serialize_profile(&candidate);
            serialized_profile_matches(&blob, &candidate)
                && ep.write_profile_blob(&blob).await.is_ok()
                && ep.verify_profile_blob(&blob).await.unwrap_or(false)
        }
    };
    if !verified {
        calibration.lock().await.persistence_status = if should_clear {
            crate::CalibrationPersistenceStatus::WriteFailed
        } else {
            crate::CalibrationPersistenceStatus::VerificationFailed
        };
        write_error_body(
            body_out,
            "UNAVAILABLE",
            "EEPROM reset verification failed",
            true,
            None,
        );
        return Err("503 Service Unavailable");
    }
    {
        let mut guard = calibration.lock().await;
        guard.profile = candidate;
        guard.persistence_status = if should_clear {
            crate::CalibrationPersistenceStatus::FactoryDefault
        } else {
            crate::CalibrationPersistenceStatus::CommitVerified
        };
    }

    body_out.clear();
    body_out.push_str(r#"{"ok":true}"#);
    Ok(result_kind)
}

pub(crate) fn parse_calibration_mode_request(
    body_in: &str,
    body_out: &mut String,
) -> Result<CalKind, &'static str> {
    ensure_calibration_api_available(body_out)?;
    let kind_s = match parse_string_field(body_in, "kind") {
        Ok(v) => v,
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            return Err("400 Bad Request");
        }
    };
    match parse_cal_mode_kind(kind_s) {
        Ok(v) => Ok(v),
        Err(msg) => {
            write_error_body(body_out, "INVALID_REQUEST", msg, false, None);
            Err("400 Bad Request")
        }
    }
}
