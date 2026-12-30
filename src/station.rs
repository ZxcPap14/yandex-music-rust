//! Пульт Яндекс Станции по локальному протоколу Glagol (`quasar.yandex.net/glagol/*`).
//!
//! ПК и колонка должны быть в одной локальной сети. Подход к протоколу и TLS-пиннингу —
//! по мотивам Workoug23123/YaShuz (GPL-3.0) и AlexxIT/YandexStation (MIT).
//!
//! Схема: `glagol/device_list` → колонки аккаунта (id, имя, IP, порт, PEM-сертификат);
//! `glagol/token` → JWT устройства; `wss://<ip>:<port>` → JSON-команды
//! (play/stop/next/prev/rewind/setVolume/playMusic/ping) и состояние в `state.playerState`.

// ring::default_provider помечен deprecated (post-quantum), но для TLS к локальной колонке он и нужен.
#![allow(deprecated)]

use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Connector, Message};

type Res<T> = Result<T, String>;

const DEVICE_LIST_URL: &str = "https://quasar.yandex.net/glagol/device_list";
const TOKEN_URL: &str = "https://quasar.yandex.net/glagol/token";
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const WS_TIMEOUT: Duration = Duration::from_secs(4);
/// Где лежит сообщение для UI, когда Яндекс не пустил к колонкам (токен со старым scope).
pub const NEEDS_RELOGIN: &str = "Нет доступа к Станции: выйдите из аккаунта и войдите заново (Настройки → Выйти), чтобы выдать приложению полные права";

/// Яндекс Станция из `quasar.yandex.net/glagol/device_list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Station {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub ips: Vec<String>,
    pub port: u16,
    pub cert_pem: Option<String>,
}

impl Station {
    /// Колонка видна в локальной сети (есть IP для подключения).
    pub fn local(&self) -> bool {
        !self.ips.is_empty()
    }
}

fn http_client() -> Res<reqwest::blocking::Client> {
    crate::http_tls::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("станция http: {e}"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Список колонок аккаунта.
pub fn discover(token: &str) -> Res<Vec<Station>> {
    let resp = http_client()?
        .get(DEVICE_LIST_URL)
        .header("Authorization", format!("OAuth {token}"))
        .send()
        .map_err(|e| format!("станция: {}", crate::config::chain(&e)))?;
    if matches!(resp.status(), reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN) {
        return Err(NEEDS_RELOGIN.into());
    }
    if !resp.status().is_success() {
        return Err(format!("glagol device_list: HTTP {}", resp.status()));
    }
    let body: Value = resp.json().map_err(|e| format!("glagol json: {e}"))?;
    if body.get("status").and_then(Value::as_str) != Some("ok") {
        return Err(format!("glagol device_list: статус {:?}", body.get("status")));
    }
    Ok(parse_stations(&body))
}

fn parse_stations(body: &Value) -> Vec<Station> {
    let Some(list) = body.get("devices").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut stations = Vec::new();
    for d in list {
        let id = d.get("id").and_then(Value::as_str).unwrap_or_default().trim();
        let platform = d.get("platform").and_then(Value::as_str).unwrap_or_default().trim();
        if id.is_empty() || platform.is_empty() {
            continue;
        }
        let name = d
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Яндекс Станция")
            .to_string();
        let mut ips: Vec<String> = d
            .pointer("/networkInfo/ip_addresses")
            .or_else(|| d.pointer("/network_info/ip_addresses"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        // IPv4 пробуем раньше IPv6.
        ips.sort_by_key(|ip| if ip.contains(':') { 1 } else { 0 });
        let port = d
            .pointer("/networkInfo/external_port")
            .or_else(|| d.pointer("/network_info/external_port"))
            .or_else(|| d.pointer("/networkInfo/port"))
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0)
            .unwrap_or(1961);
        let cert_pem = d
            .pointer("/glagol/security/server_certificate")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        stations.push(Station { id: id.to_string(), name, platform: platform.to_string(), ips, port, cert_pem });
    }
    // Сначала колонки с локальным IP.
    stations.sort_by_key(|s| if s.ips.is_empty() { 1 } else { 0 });
    stations
}

/// Короткоживущий JWT для подключения к конкретной колонке.
fn device_jwt(token: &str, st: &Station) -> Res<String> {
    let resp = http_client()?
        .get(TOKEN_URL)
        .query(&[("device_id", st.id.as_str()), ("platform", st.platform.as_str())])
        .header("Authorization", format!("OAuth {token}"))
        .send()
        .map_err(|e| format!("glagol token: {}", crate::config::chain(&e)))?;
    if matches!(resp.status(), reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN) {
        return Err(NEEDS_RELOGIN.into());
    }
    if !resp.status().is_success() {
        return Err(format!("glagol token: HTTP {}", resp.status()));
    }
    let body: Value = resp.json().map_err(|e| format!("glagol token json: {e}"))?;
    body.get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| "glagol: пустой токен устройства".into())
}

fn decode_pem_der(pem: &str) -> Option<Vec<u8>> {
    let b64: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    base64::engine::general_purpose::STANDARD.decode(b64).ok()
}

/// Верификатор TLS для локальной колонки: сверяет сертификат по pinning из `glagol/device_list`.
#[derive(Debug)]
struct StationCertVerifier {
    pinned_der: Option<Vec<u8>>,
}

impl ServerCertVerifier for StationCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if let Some(expected) = &self.pinned_der {
            if end_entity.as_ref() != expected.as_slice() {
                return Err(TlsError::InvalidCertificate(rustls::CertificateError::UnknownIssuer));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let algs = rustls::crypto::ring::default_provider().signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, &algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let algs = rustls::crypto::ring::default_provider().signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, &algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config(st: &Station) -> Res<Arc<rustls::ClientConfig>> {
    let pinned_der = st.cert_pem.as_deref().and_then(decode_pem_der);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("glagol tls: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(StationCertVerifier { pinned_der }))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Открыть wss к колонке: перебор её IP, пиннинг сертификата, таймауты чтения/записи.
fn open_glagol_ws(st: &Station, tls_cfg: &Arc<rustls::ClientConfig>, read_timeout: Duration) -> Res<tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>> {
    let mut last_err = "нет локального IP колонки (ПК и колонка должны быть в одной Wi-Fi сети)".to_string();
    for ip in &st.ips {
        let addr_str = if ip.contains(':') { format!("[{ip}]:{}", st.port) } else { format!("{ip}:{}", st.port) };
        let Ok(addr) = addr_str.parse::<SocketAddr>() else { continue };
        let tcp = match TcpStream::connect_timeout(&addr, WS_TIMEOUT) {
            Ok(t) => t,
            Err(e) => {
                last_err = format!("{addr}: {e}");
                continue;
            }
        };
        let _ = tcp.set_read_timeout(Some(read_timeout));
        let _ = tcp.set_write_timeout(Some(WS_TIMEOUT));
        let url = format!("wss://{addr_str}");
        let Ok(req) = url.into_client_request() else { continue };
        match tungstenite::client_tls_with_config(req, tcp, None, Some(Connector::Rustls(tls_cfg.clone()))) {
            Ok((ws, _)) => return Ok(ws),
            Err(e) => last_err = format!("wss {addr}: {e}"),
        }
    }
    Err(last_err)
}

/// Состояние колонки из Glagol `playerState`.
#[derive(Clone, Debug, Default)]
pub struct StationState {
    pub connected: bool,
    pub playing: bool,
    pub volume: f32,
    pub track_id: String,
    pub title: String,
    pub subtitle: String,
    pub duration: f32,
    pub progress: f32,
    pub has_next: bool,
    pub has_prev: bool,
    pub updated_at: Option<Instant>,
}

/// Команды пульту Станции.
#[derive(Clone, Debug)]
pub enum RemoteCmd {
    Play,
    Pause,
    Next,
    Prev,
    Seek(f32),
    Volume(f32),
    PlayTrack { id: String, offset_secs: f32 },
    StopAndDisconnect,
    Disconnect,
}

/// Постоянный пульт Станции поверх локального Glagol WebSocket.
#[derive(Clone)]
pub struct Remote {
    station: Station,
    tx: mpsc::Sender<RemoteCmd>,
    state: Arc<Mutex<StationState>>,
}

impl Remote {
    pub fn connect(token: String, station: Station) -> Self {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(StationState::default()));
        let st_clone = station.clone();
        let state_clone = state.clone();
        let _ = std::thread::Builder::new()
            .name("station-remote".into())
            .spawn(move || remote_loop(token, st_clone, rx, state_clone));
        Self { station, tx, state }
    }

    pub fn send(&self, cmd: RemoteCmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn name(&self) -> &str {
        &self.station.name
    }

    /// Актуальное состояние колонки; прогресс доигрывается локально, пока играет.
    pub fn state(&self) -> StationState {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if s.playing {
            if let Some(at) = s.updated_at {
                s.progress += at.elapsed().as_secs_f32();
                if s.duration > 0.0 {
                    s.progress = s.progress.min(s.duration);
                }
            }
        }
        s
    }
}

fn parse_station_state(v: &Value, dst: &mut StationState) {
    let Some(st) = v.get("state") else { return };
    dst.connected = true;
    if let Some(p) = st.get("playing").and_then(Value::as_bool) {
        dst.playing = p;
    }
    if let Some(vol) = st.get("volume").and_then(Value::as_f64) {
        dst.volume = vol.clamp(0.0, 1.0) as f32;
    }
    if let Some(ps) = st.get("playerState") {
        if let Some(id) = ps.get("id").and_then(Value::as_str) {
            dst.track_id = id.to_string();
        }
        if let Some(t) = ps.get("title").and_then(Value::as_str) {
            dst.title = t.to_string();
        }
        if let Some(sub) = ps.get("subtitle").and_then(Value::as_str) {
            dst.subtitle = sub.to_string();
        }
        if let Some(d) = ps.get("duration").and_then(Value::as_f64) {
            dst.duration = d.max(0.0) as f32;
        }
        if let Some(pr) = ps.get("progress").and_then(Value::as_f64) {
            dst.progress = pr.max(0.0) as f32;
        }
        if let Some(hn) = ps.get("hasNext").and_then(Value::as_bool) {
            dst.has_next = hn;
        }
        if let Some(hp) = ps.get("hasPrev").and_then(Value::as_bool) {
            dst.has_prev = hp;
        }
    }
    dst.updated_at = Some(Instant::now());
}

/// Числовой id яндекс-трека из `playerState.id` (`"12345"`, `"track:12345"`, `"12345:678"`).
pub fn yandex_track_id(raw: &str) -> Option<String> {
    let s = raw.trim().strip_prefix("track:").unwrap_or(raw.trim());
    let first = s.split(':').next().unwrap_or("");
    (first.len() >= 4 && first.bytes().all(|b| b.is_ascii_digit())).then(|| first.to_string())
}

fn remote_loop(token: String, st: Station, rx: mpsc::Receiver<RemoteCmd>, state: Arc<Mutex<StationState>>) {
    let Ok(tls_cfg) = tls_config(&st) else { return };
    let mut jwt = String::new();
    let mut jwt_at = Instant::now() - Duration::from_secs(3600);
    let mut ws: Option<tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>> = None;
    let mut last_ping = Instant::now() - Duration::from_secs(10);
    let mut next_connect = Instant::now();
    let mut last_error = String::new();
    let mut pending: Vec<RemoteCmd> = Vec::new();

    let send_payload = |ws_opt: &mut Option<tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>>,
                        jwt: &str,
                        payload: Value|
     -> bool {
        let Some(sock) = ws_opt.as_mut() else { return false };
        let ts = now_ms();
        let msg = json!({
            "conversationToken": jwt,
            "id": format!("station-{ts}"),
            "sentTime": ts,
            "payload": payload,
        });
        if sock.send(Message::text(msg.to_string())).is_err() {
            *ws_opt = None;
            return false;
        }
        true
    };

    loop {
        // 1) Подключаемся (JWT обновляем раз в 5 минут), с паузой между попытками.
        if ws.is_none() {
            {
                let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                s.connected = false;
            }
            if Instant::now() >= next_connect {
                if jwt.is_empty() || jwt_at.elapsed() > Duration::from_secs(300) {
                    match device_jwt(&token, &st) {
                        Ok(j) => {
                            jwt = j;
                            jwt_at = Instant::now();
                        }
                        Err(e) => {
                            if last_error != e {
                                crate::config::log(format!("glagol remote jwt: {e}"));
                                last_error = e;
                            }
                        }
                    }
                }
                if !jwt.is_empty() {
                    match open_glagol_ws(&st, &tls_cfg, Duration::from_millis(120)) {
                        Ok(sock) => {
                            ws = Some(sock);
                            let _ = send_payload(&mut ws, &jwt, json!({ "command": "ping" }));
                            last_ping = Instant::now();
                            last_error.clear();
                        }
                        Err(e) => {
                            if last_error != e {
                                crate::config::log(format!("glagol remote {}: {e}", st.name));
                                last_error = e;
                            }
                            next_connect = Instant::now() + Duration::from_secs(2);
                        }
                    }
                } else {
                    next_connect = Instant::now() + Duration::from_secs(3);
                }
            }
        }

        // 2) Команды пользователя (и отложенные, пока не подключились).
        let mut disconnect = false;
        let mut cmds: Vec<RemoteCmd> = pending.drain(..).collect();
        cmds.extend(rx.try_iter());
        for cmd in cmds {
            match cmd {
                RemoteCmd::Play => {
                    let _ = send_payload(&mut ws, &jwt, json!({ "command": "play" }));
                    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                    s.playing = true;
                    s.updated_at = Some(Instant::now());
                }
                RemoteCmd::Pause => {
                    let _ = send_payload(&mut ws, &jwt, json!({ "command": "stop" }));
                    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                    s.playing = false;
                    s.updated_at = Some(Instant::now());
                }
                RemoteCmd::Next => {
                    let _ = send_payload(&mut ws, &jwt, json!({ "command": "next" }));
                }
                RemoteCmd::Prev => {
                    let _ = send_payload(&mut ws, &jwt, json!({ "command": "prev" }));
                }
                RemoteCmd::Seek(pos) => {
                    let pos = pos.max(0.0);
                    let _ = send_payload(&mut ws, &jwt, json!({ "command": "rewind", "position": pos }));
                    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                    s.progress = pos;
                    s.updated_at = Some(Instant::now());
                }
                RemoteCmd::Volume(v) => {
                    let vol = (v.clamp(0.0, 1.0) * 10.0).round() / 10.0;
                    let _ = send_payload(&mut ws, &jwt, json!({ "command": "setVolume", "volume": vol }));
                    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                    s.volume = vol;
                }
                RemoteCmd::PlayTrack { id, offset_secs } => {
                    let mut payload = json!({ "command": "playMusic", "id": id, "type": "track" });
                    if offset_secs.is_finite() && offset_secs >= 1.0 {
                        payload["offset"] = json!(offset_secs.floor() as u64);
                    }
                    let _ = send_payload(&mut ws, &jwt, payload);
                }
                RemoteCmd::StopAndDisconnect => {
                    let _ = send_payload(&mut ws, &jwt, json!({ "command": "stop" }));
                    disconnect = true;
                }
                RemoteCmd::Disconnect => {
                    disconnect = true;
                }
            }
        }
        if disconnect {
            if let Some(mut sock) = ws.take() {
                let _ = sock.close(None);
            }
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            s.connected = false;
            return;
        }

        // 3) Периодический ping раз в 4 секунды — иначе колонка рвёт соединение.
        if ws.is_some() && last_ping.elapsed() >= Duration::from_secs(4) {
            let _ = send_payload(&mut ws, &jwt, json!({ "command": "ping" }));
            last_ping = Instant::now();
        }

        // 4) Читаем состояние от колонки (таймаут 120 мс).
        if let Some(sock) = ws.as_mut() {
            match sock.read() {
                Ok(Message::Text(txt)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                        parse_station_state(&v, &mut s);
                    }
                }
                Ok(Message::Ping(d)) => {
                    let _ = sock.send(Message::Pong(d));
                }
                Ok(Message::Close(_)) => {
                    ws = None;
                    next_connect = Instant::now() + Duration::from_secs(2);
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(ref e))
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => {
                    ws = None;
                    next_connect = Instant::now() + Duration::from_secs(2);
                }
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(RemoteCmd::Disconnect | RemoteCmd::StopAndDisconnect) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Ok(cmd) => pending.push(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stations_prefers_ipv4_and_local_devices() {
        let json = json!({
            "status": "ok",
            "devices": [
                { "id": "d1", "name": "Кухня", "platform": "yandexmini", "networkInfo": { "ip_addresses": ["192.168.0.5"], "external_port": 1961 },
                  "glagol": { "security": { "server_certificate": "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----" } } },
                { "id": "d2", "name": "Спальня", "platform": "yandexstation", "networkInfo": { "ip_addresses": [] } },
                { "id": "", "name": "Мусор", "platform": "x" }
            ]
        });
        let list = parse_stations(&json);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "d1");
        assert!(list[0].local());
        assert_eq!(list[0].port, 1961);
        assert_eq!(list[0].cert_pem.as_deref().and_then(decode_pem_der), Some(vec![1, 2, 3]));
        assert!(!list[1].local());
        assert_eq!(list[1].port, 1961);
    }

    #[test]
    fn parse_state_reads_player_state() {
        let v = json!({ "state": { "playing": true, "volume": 0.4, "playerState": {
            "id": "12345678:999", "title": "Трек", "subtitle": "Исполнитель",
            "duration": 180.0, "progress": 12.5, "hasNext": true, "hasPrev": false } } });
        let mut st = StationState::default();
        parse_station_state(&v, &mut st);
        assert!(st.connected && st.playing);
        assert!((st.volume - 0.4).abs() < 1e-6);
        assert_eq!(st.track_id, "12345678:999");
        assert_eq!(st.title, "Трек");
        assert_eq!(st.subtitle, "Исполнитель");
        assert_eq!(yandex_track_id(&st.track_id).as_deref(), Some("12345678"));
        assert_eq!(yandex_track_id("track:42"), None);
        assert_eq!(yandex_track_id("sc:1"), None);
    }
}
