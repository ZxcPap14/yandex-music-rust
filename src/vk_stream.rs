//! Поток треков ВКонтакте: прямые mp3 и HLS (AES-128-CBC + MPEG-TS → элементарный
//! аудиопоток ADTS AAC / MP3), который декодирует symphonia через `stream::Buf`.

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::Res;
use crate::stream::Buf;

/// Потолок размера одного трека: длиннее 40 минут VK-аудио не бывает.
const LIMIT: usize = 48 << 20;

struct Segment {
    url: String,
    key: Option<[u8; 16]>,
    iv: Option<[u8; 16]>,
    seq: u128,
}

fn fetch_bytes(client: &reqwest::blocking::Client, url: &str) -> Res<Vec<u8>> {
    let mut resp = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .map_err(|e| format!("ВКонтакте: сеть недоступна ({e})"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("ВКонтакте: сервер вернул {} ({url})", status.as_u16()));
    }
    let mut data = Vec::new();
    resp.by_ref()
        .take((LIMIT + (8 << 20)) as u64)
        .read_to_end(&mut data)
        .map_err(|e| format!("ВКонтакте: поток не прочитан ({e})"))?;
    Ok(data)
}

fn fetch_text(client: &reqwest::blocking::Client, url: &str) -> Res<String> {
    let data = fetch_bytes(client, url)?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

pub(crate) fn parse_hls_attributes(s: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut parts: Vec<String> = Vec::new();
    for c in s.chars() {
        if c == '"' {
            in_quotes = !in_quotes;
            current.push(c);
        } else if c == ',' && !in_quotes {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    for part in parts {
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim().to_string();
            let mut value = value.trim().to_string();
            if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
                value = value[1..value.len() - 1].to_string();
            }
            map.insert(key, value);
        }
    }
    map
}

pub(crate) fn parse_hex_iv(s: &str) -> Option<[u8; 16]> {
    let hex = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    if hex.len() != 32 {
        return None;
    }
    let mut iv = [0u8; 16];
    for (i, b) in iv.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

/// AES-128-CBC без снятия паддинга: сегменты VOD-потока часто выровнены по блокам
/// без PKCS7, поэтому сначала пробуем снять паддинг, а при неудаче берём сырой текст.
fn aes128_cbc_decrypt(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Res<Vec<u8>> {
    use aes::Aes128;
    use cbc::cipher::{
        block_padding::{NoPadding, Pkcs7},
        BlockModeDecrypt, KeyIvInit,
    };
    type Aes128CbcDec = cbc::Decryptor<Aes128>;
    if let Ok(plain) = Aes128CbcDec::new(key.into(), iv.into()).decrypt_padded_vec::<Pkcs7>(data) {
        return Ok(plain);
    }
    Aes128CbcDec::new(key.into(), iv.into())
        .decrypt_padded_vec::<NoPadding>(data)
        .map_err(|_| "ВКонтакте: не удалось расшифровать сегмент HLS".to_string())
}

/// Достаёт элементарный аудиопоток из MPEG-TS (188-байтные пакеты): PAT → PID PMT,
/// PMT → первый аудио-ES (ADTS AAC или MP3), из PES-пакетов этого PID — полезная нагрузка.
/// `audio_pid` живёт между сегментами: PAT/PMT повторяют не в каждом сегменте.
pub(crate) fn demux_ts_audio(ts: &[u8], audio_pid: &mut Option<u16>, out: &mut Vec<u8>) {
    const PKT_LEN: usize = 188;
    let mut pmt_pid: Option<u16> = None;
    // Остаток ES-данных текущего PES по PES_packet_length: отсекает 0xFF-добивку TS-пакетов.
    let mut pes_left: Option<usize> = None;
    let mut offset = 0;
    while offset + PKT_LEN <= ts.len() {
        let pkt = &ts[offset..offset + PKT_LEN];
        offset += PKT_LEN;
        if pkt[0] != 0x47 {
            continue;
        }
        let payload_unit_start = pkt[1] & 0x40 != 0;
        let pid = (((pkt[1] & 0x1F) as u16) << 8) | pkt[2] as u16;
        let afc = (pkt[3] & 0x30) >> 4;
        let mut start = 4usize;
        if afc == 0b10 {
            continue;
        }
        if afc == 0b11 {
            start = 5 + pkt[4] as usize;
        }
        if start >= PKT_LEN {
            continue;
        }
        let payload = &pkt[start..];

        // PAT: номер программы → PID таблицы PMT.
        if pid == 0 && payload_unit_start && pmt_pid.is_none() {
            let pointer = payload[0] as usize;
            if pointer + 8 > payload.len() {
                continue;
            }
            let section = &payload[1 + pointer..];
            if section.len() < 8 {
                continue;
            }
            let section_length = (((section[1] & 0x0F) as usize) << 8) | section[2] as usize;
            let end = (3 + section_length).saturating_sub(4).min(section.len());
            let mut p = 8;
            while p + 4 <= end {
                let program = ((section[p] as u16) << 8) | section[p + 1] as u16;
                let pid_val = (((section[p + 2] & 0x1F) as u16) << 8) | section[p + 3] as u16;
                if program != 0 {
                    pmt_pid = Some(pid_val);
                    break;
                }
                p += 4;
            }
            continue;
        }

        // PMT: первый элементарный поток аудио (MPEG-1/2 audio, ADTS AAC, LATM AAC).
        if audio_pid.is_none() && Some(pid) == pmt_pid && payload_unit_start {
            let pointer = payload[0] as usize;
            if pointer + 12 > payload.len() {
                continue;
            }
            let section = &payload[1 + pointer..];
            if section.len() < 12 {
                continue;
            }
            let section_length = (((section[1] & 0x0F) as usize) << 8) | section[2] as usize;
            let program_info_length = (((section[10] & 0x0F) as usize) << 8) | section[11] as usize;
            let mut p = 12 + program_info_length;
            let end = (3 + section_length).saturating_sub(4).min(section.len());
            while p + 5 <= end {
                let stream_type = section[p];
                let es_pid = (((section[p + 1] & 0x1F) as u16) << 8) | section[p + 2] as u16;
                let es_info_length = (((section[p + 3] & 0x0F) as usize) << 8) | section[p + 4] as usize;
                if matches!(stream_type, 0x03 | 0x04 | 0x0F | 0x11) {
                    *audio_pid = Some(es_pid);
                    break;
                }
                p += 5 + es_info_length;
            }
            continue;
        }

        // Полезная нагрузка аудио ES; у начала PES пропускаем его заголовок.
        if Some(pid) == *audio_pid {
            if payload_unit_start {
                if payload.len() < 9 {
                    continue;
                }
                let header_data_len = payload[8] as usize;
                let header_len = 9 + header_data_len;
                let data = if header_len < payload.len() { &payload[header_len..] } else { &[] };
                let pes_len = ((payload[4] as usize) << 8) | payload[5] as usize;
                let take = if pes_len >= 3 + header_data_len {
                    let es_total = pes_len - 3 - header_data_len;
                    pes_left = Some(es_total.saturating_sub(data.len()));
                    data.len().min(es_total)
                } else {
                    pes_left = None;
                    data.len()
                };
                out.extend_from_slice(&data[..take]);
            } else {
                match pes_left {
                    Some(left) => {
                        let n = left.min(payload.len());
                        pes_left = Some(left - n);
                        out.extend_from_slice(&payload[..n]);
                    }
                    None => out.extend_from_slice(payload),
                }
            }
        }
    }
}

fn parse_segments(text: &str, base: &reqwest::Url, client: &reqwest::blocking::Client) -> Res<Vec<Segment>> {
    let mut segments = Vec::new();
    let mut key: Option<[u8; 16]> = None;
    let mut iv: Option<[u8; 16]> = None;
    let mut media_sequence: u128 = 0;
    let mut key_cache: HashMap<String, [u8; 16]> = HashMap::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = rest.trim().parse().unwrap_or(0);
            continue;
        }
        if let Some(rest) = t.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_hls_attributes(rest);
            match attrs.get("METHOD").map(String::as_str) {
                Some("NONE") | None => {
                    key = None;
                    iv = None;
                }
                Some("AES-128") => {
                    let uri = attrs.get("URI").ok_or_else(|| "ВКонтакте: в EXT-X-KEY нет URI".to_string())?;
                    let key_url = base
                        .join(uri)
                        .map_err(|e| format!("ВКонтакте: адрес ключа HLS не разобран ({e})"))?
                        .to_string();
                    let k = match key_cache.get(&key_url) {
                        Some(k) => *k,
                        None => {
                            let bytes = fetch_bytes(client, &key_url)?;
                            if bytes.len() != 16 {
                                return Err("ВКонтакте: ключ HLS неожиданной длины".into());
                            }
                            let mut k = [0u8; 16];
                            k.copy_from_slice(&bytes);
                            key_cache.insert(key_url, k);
                            k
                        }
                    };
                    key = Some(k);
                    iv = attrs.get("IV").and_then(|v| parse_hex_iv(v));
                }
                Some(other) => return Err(format!("ВКонтакте: шифрование HLS {other} не поддерживается")),
            }
            continue;
        }
        if !t.is_empty() && !t.starts_with('#') {
            let url = base
                .join(t)
                .map_err(|e| format!("ВКонтакте: адрес сегмента HLS не разобран ({e})"))?
                .to_string();
            segments.push(Segment { url, key, iv, seq: media_sequence });
            media_sequence += 1;
        }
    }
    Ok(segments)
}

fn hls_stream(id: &str, disk_key: &str, url: &str, started: Instant) -> Res<Arc<Buf>> {
    let client = crate::vk::http_client();
    let text = fetch_text(client, url)?;
    // Мастер-плейлист: берём первый вариант качества.
    let (text, base) = if text.contains("#EXT-X-STREAM-INF") {
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .ok_or_else(|| "ВКонтакте: в мастер-плейлисте нет варианта потока".to_string())?;
        let base = reqwest::Url::parse(url).map_err(|e| format!("ВКонтакте: адрес потока не разобран ({e})"))?;
        let variant = base
            .join(line)
            .map_err(|e| format!("ВКонтакте: адрес варианта потока не разобран ({e})"))?
            .to_string();
        let base = reqwest::Url::parse(&variant).map_err(|e| format!("ВКонтакте: адрес варианта потока не разобран ({e})"))?;
        (fetch_text(client, &variant)?, base)
    } else {
        let base = reqwest::Url::parse(url).map_err(|e| format!("ВКонтакте: адрес потока не разобран ({e})"))?;
        (text, base)
    };
    let segments = parse_segments(&text, &base, client)?;
    if segments.is_empty() {
        return Err("ВКонтакте: в HLS-плейлисте нет сегментов".into());
    }
    let buf = Buf::streaming(None).map_err(|e| format!("ВКонтакте: {e}"))?;
    let write_buf = buf.clone();
    let id = id.to_string();
    let disk_key = disk_key.to_string();
    std::thread::spawn(move || {
        let client = crate::vk::http_client();
        let mut all: Vec<u8> = Vec::new();
        let mut audio_pid: Option<u16> = None;
        let mut err: Option<String> = None;
        let mut logged = false;
        for seg in segments {
            let bytes = match fetch_bytes(client, &seg.url) {
                Ok(b) => b,
                Err(e) => {
                    err = Some(e);
                    break;
                }
            };
            let decrypted;
            let data: &[u8] = match seg.key {
                Some(k) => {
                    let iv = seg.iv.unwrap_or_else(|| {
                        let mut b = [0u8; 16];
                        b.copy_from_slice(&seg.seq.to_be_bytes());
                        b
                    });
                    match aes128_cbc_decrypt(&bytes, &k, &iv) {
                        Ok(d) => {
                            decrypted = d;
                            &decrypted
                        }
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                None => &bytes,
            };
            let mut out = Vec::new();
            demux_ts_audio(data, &mut audio_pid, &mut out);
            if out.is_empty() {
                continue;
            }
            if all.len() + out.len() > LIMIT {
                err = Some("ВКонтакте: трек слишком длинный для буфера".into());
                break;
            }
            all.extend_from_slice(&out);
            if let Err(e) = write_buf.push(&out) {
                err = Some(format!("ВКонтакте: {e}"));
                break;
            }
            if !logged {
                logged = true;
                let _ = crate::config::log(format!("ВКонтакте: поток {id} старт через {} мс", started.elapsed().as_millis()));
            }
        }
        match err {
            Some(e) => write_buf.fail(e),
            None if all.is_empty() => write_buf.fail("ВКонтакте: в потоке не нашлось аудио".to_string()),
            None => {
                write_buf.finish();
                crate::sc::save_disk(&disk_key, &all);
            }
        }
    });
    Ok(buf)
}

fn open_media(disk_key: &str, url: &str, started: Instant) -> Res<Arc<Buf>> {
    if url.contains("m3u8") {
        return hls_stream(disk_key, disk_key, url, started);
    }
    let data = fetch_bytes(crate::vk::http_client(), url)?;
    if data.is_empty() {
        return Err("ВКонтакте: сервер вернул пустой ответ".into());
    }
    crate::sc::save_disk(disk_key, &data);
    Ok(Buf::complete_bytes(data))
}

/// Поток трека ВКонтакте по id `vk:…` (или без префикса). Сначала диск-кэш, затем
/// прямая ссылка из API; при ошибке (ссылка истекла) один раз обновляет её.
pub fn track_stream(id: &str) -> Res<Arc<Buf>> {
    let id = if id.starts_with("vk:") { id.to_string() } else { format!("vk:{id}") };
    let disk_key = format!("vk_{}", id.trim_start_matches("vk:"));
    if let Some(data) = crate::sc::load_disk(&disk_key) {
        return Ok(Buf::complete_bytes(data));
    }
    let started = Instant::now();
    let url = crate::vk::audio_url(&id, false)?;
    match open_media(&disk_key, &url, started) {
        Ok(buf) => Ok(buf),
        Err(first) => {
            let url = crate::vk::audio_url(&id, true).map_err(|e| format!("{first}; {e}"))?;
            open_media(&disk_key, &url, started)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::{block_padding::NoPadding, BlockModeEncrypt, KeyIvInit};

    #[test]
    fn hls_attributes_and_iv_parse() {
        let a = parse_hls_attributes("METHOD=AES-128,URI=\"https://cdn/key.bin?id=1,2\",IV=0x000102030405060708090A0B0C0D0E0F");
        assert_eq!(a.get("METHOD").unwrap(), "AES-128");
        assert_eq!(a.get("URI").unwrap(), "https://cdn/key.bin?id=1,2");
        assert_eq!(parse_hex_iv(a.get("IV").unwrap()).unwrap(), [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        assert!(parse_hex_iv("0x1234").is_none());
    }

    #[test]
    fn aes128_cbc_decrypts_known_vector() {
        // NIST SP 800-38A, F.2.1, блок 1 (AES-128-CBC).
        let key: [u8; 16] = [0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c];
        let iv: [u8; 16] = [0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f];
        let plain: [u8; 16] = [0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93, 0x17, 0x2a];
        let cipher = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into())
            .encrypt_padded_vec::<NoPadding>(&plain);
        assert_eq!(cipher, vec![0x76, 0x49, 0xab, 0xac, 0x81, 0x19, 0xb2, 0x46, 0xce, 0xe9, 0x8e, 0x9b, 0x12, 0xe9, 0x19, 0x7d]);
        let out = aes128_cbc_decrypt(&cipher, &key, &iv).unwrap();
        assert_eq!(&out[..16], &plain);
    }

    fn ts_packet(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0xFFu8; 188];
        p[0] = 0x47;
        p[1] = ((pid >> 8) as u8 & 0x1F) | if pusi { 0x40 } else { 0 };
        p[2] = pid as u8;
        p[3] = 0x10; // только полезная нагрузка
        p[4..4 + payload.len()].copy_from_slice(payload);
        p
    }

    #[test]
    fn ts_demux_finds_audio_pid_and_strips_pes_header() {
        // PAT: программа 1 → PMT PID 0x100.
        let pat_section = [0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00, 0x00, 0x00, 0x00, 0x00];
        let mut pat = vec![0u8]; // pointer_field
        pat.extend_from_slice(&pat_section);
        // PMT: один аудиопоток ADTS AAC (0x0F) на PID 0x101.
        let pmt_section = [
            0x02, 0xB0, 0x12, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x01, 0xF0, 0x00, 0x0F, 0xE1, 0x01, 0xF0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut pmt = vec![0u8];
        pmt.extend_from_slice(&pmt_section[..17]); // без CRC: section_length=0x12 → 3+18-4 = 17 байт
        let mut ts = Vec::new();
        ts.extend(ts_packet(0, true, &pat));
        ts.extend(ts_packet(0x100, true, &pmt));
        // PES-1 на PID 0x101: 00 00 01 C0, длина 0x000F (3 + 3 опциональных + 9 ES), флаги PTS, hdr_len=3,
        // 3 байта PTS, затем ADTS; остаток 188-байтного пакета — добивка 0xFF.
        let es = [0xFF, 0xF1, 0x50, 0x80, 0x01, 0x1F, 0xFC, 0xAA, 0xBB];
        let mut pes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x0F, 0x80, 0x00, 0x03, 0, 0, 0];
        pes.extend_from_slice(&es);
        ts.extend(ts_packet(0x101, true, &pes));
        // PES-2 (новый PES без опционального заголовка): 00 00 01 C0, длина 5 (3 + 2 ES), флаги 80 00, hdr_len=0.
        let mut pes2 = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x05, 0x80, 0x00, 0x00];
        pes2.extend_from_slice(&[0xCC, 0xDD]);
        ts.extend(ts_packet(0x101, true, &pes2));
        let mut pid = None;
        let mut out = Vec::new();
        demux_ts_audio(&ts, &mut pid, &mut out);
        assert_eq!(pid, Some(0x101));
        // Только полезная нагрузка PES: 9 байт ES из первого + 2 байта из второго, без 0xFF-добивки.
        assert_eq!(out.len(), es.len() + 2);
        assert_eq!(&out[..es.len()], &es);
        assert_eq!(&out[out.len() - 2..], &[0xCC, 0xDD]);
    }
}
