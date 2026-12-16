//! Трек играет, пока докачивается: декодер читает то, что уже пришло, и ждёт остальное.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Сколько ждать следующих байтов, прежде чем считать загрузку оборвавшейся.
const STALL: Duration = Duration::from_secs(30);
pub(crate) const REPLACEMENT_LIMIT: u64 = 128 << 20;
const MEMORY_LIMIT: usize = 8 << 20;

enum Storage {
    Memory(Vec<u8>),
    Disk { file: File, len: u64 },
}

impl Default for Storage {
    fn default() -> Self {
        Self::Memory(Vec::new())
    }
}

impl Storage {
    fn with_length(length: Option<u64>) -> io::Result<Self> {
        if length.is_some_and(|n| n > MEMORY_LIMIT as u64) {
            return Ok(Self::Disk { file: tempfile::tempfile()?, len: 0 });
        }
        Ok(Self::Memory(Vec::with_capacity(length.unwrap_or(0) as usize)))
    }

    fn len(&self) -> u64 {
        match self {
            Self::Memory(data) => data.len() as u64,
            Self::Disk { len, .. } => *len,
        }
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() { return Ok(()); }
        if let Self::Memory(data) = self {
            let needed = data.len().saturating_add(bytes.len());
            if needed <= MEMORY_LIMIT {
                if needed > data.capacity() {
                    data.reserve_exact(needed.next_power_of_two() - data.len());
                }
                data.extend_from_slice(bytes);
                return Ok(());
            }
            let mut file = tempfile::tempfile()?;
            file.write_all(data)?;
            *self = Self::Disk { file, len: data.len() as u64 };
        }
        if let Self::Disk { file, len } = self {
            file.seek(SeekFrom::Start(*len))?;
            file.write_all(bytes)?;
            *len += bytes.len() as u64;
        }
        Ok(())
    }

    fn read_at(&mut self, position: u64, out: &mut [u8]) -> io::Result<usize> {
        let len = (out.len() as u64).min(self.len().saturating_sub(position)) as usize;
        if len == 0 { return Ok(0); }
        match self {
            Self::Memory(data) => {
                let from = position as usize;
                out[..len].copy_from_slice(&data[from..from + len]);
                Ok(len)
            }
            Self::Disk { file, .. } => {
                file.seek(SeekFrom::Start(position))?;
                file.read(&mut out[..len])
            }
        }
    }
}

#[derive(Default)]
struct State {
    probe_until: Option<Instant>,
    data: Storage,
    len: Option<u64>,
    done: bool,
    err: Option<String>,
}

impl State {
    fn receive(&mut self, bytes: &[u8], limit: Option<u64>) -> io::Result<()> {
        let received = self.data.len();
        if bytes.is_empty() && self.len.is_some_and(|expected| expected != received) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "неполный аудиофайл"));
        }
        if limit.is_some_and(|max| bytes.len() as u64 > max.saturating_sub(received)) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "слишком большой аудиофайл"));
        }
        self.data.append(bytes)
    }
}

#[derive(Default)]
pub struct Buf {
    pub replacement: bool,
    //shortcut: стриминговый буфер прикидывается несикаемым, пока не докачается: иначе
    //symphonia isomp4 в try_new сканирует весь файл атом за атомом до конца трека.
    hide_seekable: std::sync::atomic::AtomicBool,
    state: Mutex<State>,
    cv: Condvar,
}

impl Buf {
    /// Качает ответ в фоне. Если буфер больше никому не нужен (трек пропустили), загрузка
    /// останавливается.
    pub fn download(mut resp: reqwest::blocking::Response, probe_until: Option<Instant>) -> io::Result<Arc<Buf>> {
        let buf = Arc::new(Buf { replacement: probe_until.is_some(), ..Default::default() });
        {
            let mut st = buf.state.lock().unwrap();
            st.probe_until = probe_until;
            st.len = resp.content_length();
            st.data = Storage::with_length(st.len)?;
        }
        let limit = buf.replacement.then_some(REPLACEMENT_LIMIT);
        let b = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                if Arc::strong_count(&b) == 1 {
                    return;
                }
                let res = resp.read(&mut chunk);
                let mut st = b.state.lock().unwrap();
                match res.and_then(|n| st.receive(&chunk[..n], limit).map(|()| n)) {
                    Ok(0) => st.done = true,
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        st.err = Some(format!("сеть: {e}"));
                        st.done = true;
                    }
                }
                let done = st.done;
                drop(st);
                b.cv.notify_all();
                if done {
                    return;
                }
            }
        });
        Ok(buf)
    }

    /// Уже целиком лежащие в памяти данные (SoundCloud отдаёт готовый fMP4).
    pub fn complete_bytes(bytes: Vec<u8>) -> Arc<Buf> {
        let state = State { len: Some(bytes.len() as u64), done: true, data: Storage::Memory(bytes), ..Default::default() };
        Arc::new(Buf { state: Mutex::new(state), ..Default::default() })
    }

    /// Пустой буфер известной длины: сюда дозаписывает загрузчик (SoundCloud-стрим).
    pub fn streaming(len: Option<u64>) -> io::Result<Arc<Buf>> {
        let state = State { len, data: Storage::with_length(len)?, ..Default::default() };
        Ok(Arc::new(Buf { hide_seekable: true.into(), state: Mutex::new(state), ..Default::default() }))
    }

    /// Пометить буфер скачивания как «не seekable до конца» (для YouTube: symphonia иначе
    /// сканирует весь fMP4 до старта).
    pub fn hide_seekable(&self) {
        self.hide_seekable.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn push(&self, bytes: &[u8]) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        if st.done || st.err.is_some() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "поток уже закрыт"));
        }
        let r = st.receive(bytes, None);
        drop(st);
        self.cv.notify_all();
        r
    }

    pub fn finish(&self) {
        let mut st = self.state.lock().unwrap();
        if st.err.is_none() && st.len.is_some_and(|len| st.data.len() < len) {
            st.err = Some("неполный аудиофайл".into());
        }
        st.done = true;
        drop(st);
        self.cv.notify_all();
    }

    pub fn fail(&self, msg: String) {
        let mut st = self.state.lock().unwrap();
        if st.err.is_none() {
            st.err = Some(msg);
        }
        st.done = true;
        drop(st);
        self.cv.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn completed_bytes(bytes: Vec<u8>) -> Arc<Self> {
        let state = State { len: Some(bytes.len() as u64), done: true, data: Storage::Memory(bytes), ..Default::default() };
        Arc::new(Self { state: Mutex::new(state), ..Default::default() })
    }

    pub fn finish_probe(&self) {
        self.state.lock().unwrap().probe_until = None;
    }

    pub fn failed(&self) -> bool {
        self.state.lock().unwrap().err.is_some()
    }

    pub fn complete(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.done && state.err.is_none()
    }

    pub fn reader(self: &Arc<Self>) -> Reader {
        Reader { buf: self.clone(), pos: 0 }
    }

    /// Ждёт, пока придёт больше `pos` байтов или загрузка закончится.
    fn wait_past(&self, pos: u64) -> io::Result<MutexGuard<'_, State>> {
        let mut st = self.state.lock().unwrap();
        while st.data.len() <= pos && !st.done {
            let timeout = st.probe_until.map_or(STALL, |end| end.saturating_duration_since(Instant::now()));
            let (next, t) = self.cv.wait_timeout(st, timeout).unwrap();
            st = next;
            if t.timed_out() && st.data.len() <= pos && !st.done {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "трек перестал загружаться"));
            }
        }
        Ok(st)
    }
}

pub struct Reader {
    buf: Arc<Buf>,
    pos: u64,
}

impl symphonia::core::io::MediaSource for Reader {
    fn is_seekable(&self) -> bool {
        let state = self.buf.state.lock().unwrap();
        if self.buf.hide_seekable.load(std::sync::atomic::Ordering::Relaxed) {
            return state.done;
        }
        if state.done { true } else { state.len.is_some() }
    }

    fn byte_len(&self) -> Option<u64> {
        let state = self.buf.state.lock().unwrap();
        if state.done { Some(state.data.len()) } else { state.len }
    }
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut st = self.buf.wait_past(self.pos)?;
        let have = st.data.len();
        if self.pos >= have {
            return match &st.err {
                Some(e) => Err(io::Error::other(e.clone())),
                None => Ok(0),
            };
        }
        let n = st.data.read_at(self.pos, out)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => {
                let len = {
                    let st = self.buf.state.lock().unwrap();
                    st.len
                };
                let len = match len {
                    Some(n) => n,
                    None => self.buf.wait_past(u64::MAX)?.data.len(),
                };
                len.checked_add_signed(d)
            }
        };
        self.pos = pos.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "позиция до начала файла"))?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_waits_for_data() {
        let buf = Arc::new(Buf::default());
        let mut r = buf.reader();
        let b = buf.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            b.state.lock().unwrap().data.append(b"abc").unwrap();
            b.cv.notify_all();
            std::thread::sleep(Duration::from_millis(50));
            let mut st = b.state.lock().unwrap();
            st.data.append(b"de").unwrap();
            st.done = true;
            drop(st);
            b.cv.notify_all();
        });
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        t.join().unwrap();
        assert_eq!(all, b"abcde");
        assert_eq!(r.seek(SeekFrom::End(-2)).unwrap(), 3);
        let mut tail = String::new();
        r.read_to_string(&mut tail).unwrap();
        assert_eq!(tail, "de");
    }

    #[test]
    fn enforces_stream_limit_without_content_length() {
        let mut state = State::default();
        state.receive(b"123", Some(5)).unwrap();
        state.receive(b"45", Some(5)).unwrap();
        assert!(state.receive(b"6", Some(5)).is_err());
        assert_eq!(state.data.len(), 5);
        state.receive(&[], Some(5)).unwrap();
        state.len = Some(6);
        assert!(state.receive(&[], Some(5)).is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "measures an isolated Windows process"]
    fn windows_memory_during_consecutive_streams() {
        fn peak_working_set() -> u64 {
            let query = format!("(Get-Process -Id {}).PeakWorkingSet64", std::process::id());
            let output = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &query]).output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().parse().unwrap()
        }
        let chunk = vec![0x5a; 64 * 1024];
        let before = peak_working_set();
        let mut previous = None;
        for _ in 0..4 {
            let mut state = State::default();
            for _ in 0..1024 {
                state.receive(&chunk, Some(REPLACEMENT_LIMIT)).unwrap();
            }
            assert!(matches!(state.data, Storage::Disk { .. }));
            assert_eq!(state.data.len(), 64 << 20);
            let mut tail = [0; 8];
            state.data.read_at((64 << 20) - 8, &mut tail).unwrap();
            assert_eq!(tail, [0x5a; 8]);
            previous.replace(state);
        }
        let after = peak_working_set();
        drop(previous);
        println!("Windows peak working set: {before} -> {after} bytes, 4 x 64 MiB of audio");
        assert!(after.saturating_sub(before) < 32 << 20);
    }

    #[test]
    fn long_stream_keeps_seekable_data_on_disk() {
        assert!(matches!(Storage::with_length(Some(1 << 32)).unwrap(), Storage::Disk { .. }));
        let mut data = Storage::default();
        let chunk = [b'a'; 64 * 1024];
        for _ in 0..MEMORY_LIMIT / chunk.len() {
            data.append(&chunk).unwrap();
        }
        data.append(b"bcd").unwrap();
        assert!(matches!(data, Storage::Disk { .. }));
        let mut tail = [0; 4];
        assert_eq!(data.read_at(MEMORY_LIMIT as u64 - 1, &mut tail).unwrap(), 4);
        assert_eq!(&tail, b"abcd");
    }
}
