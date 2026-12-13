use ort::{session::Session, value::Tensor};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, io::{Read, Write}, path::PathBuf, sync::{Mutex, OnceLock, atomic::{AtomicBool, AtomicU64, Ordering}}, time::Duration};

type Result<T> = std::result::Result<T, String>;

struct Model {
    name: &'static str,
    url: &'static str,
    sha: &'static str,
    size: usize,
}

const EVENTS: Model = Model {
    name: "events-1510041d.onnx",
    url: "https://huggingface.co/rostrumstudios/yamnet/resolve/8a60ee8ab77a3306461331f5011a1df603f4b38b/yamnet.onnx",
    sha: "1510041dce24a2e9e84ec546807ac408ae496da6d1ed41bc3ccba649623f8e19",
    size: 16_093_603,
};
const VOCALS: Model = Model {
    name: "vocals-f27742bb.onnx",
    url: "https://huggingface.co/MixDirective/open-unmix-umxhq-vocals-onnx/resolve/e06097d3193a4c3168b5ddd2a479a680b1176c16/model.onnx",
    sha: "f27742bb52b24cb039614dc76d0764e279df3eb2a9d6daa82c6daee3369ec747",
    size: 35_623_512,
};

fn verify(bytes: &[u8], model: &Model) -> bool {
    bytes.len() == model.size && format!("{:x}", Sha256::digest(bytes)) == model.sha
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static READY: AtomicU64 = AtomicU64::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static STATUS: Mutex<String> = Mutex::new(String::new());

pub(crate) fn ready() -> bool { ENABLED.load(Ordering::Acquire) && READY.load(Ordering::Acquire) == GENERATION.load(Ordering::Acquire) }

pub(crate) fn status() -> String { STATUS.lock().unwrap().clone() }

fn active(generation: u64) -> Result<()> {
    if ENABLED.load(Ordering::Acquire) && GENERATION.load(Ordering::Acquire) == generation { Ok(()) }
    else { Err("Загрузка отменена".into()) }
}

fn report(generation: u64, message: String) {
    let mut status = STATUS.lock().unwrap();
    if active(generation).is_ok() { *status = message; }
}

pub(crate) fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    READY.store(0, Ordering::Release);
    if !enabled {
        STATUS.lock().unwrap().clear();
        std::thread::spawn(|| {
            let mut sessions = sessions().lock().unwrap();
            if !ENABLED.load(Ordering::Acquire) { sessions.clear(); }
        });
        return;
    }
    report(generation, "Подготовка моделей…".into());
    std::thread::spawn(move || {
        match prepare(generation) {
            Ok(()) if active(generation).is_ok() => {
                READY.store(generation, Ordering::Release);
                report(generation, "Готово".into());
            }
            Err(error) if active(generation).is_ok() => {
                crate::config::log(format!("расширенный автомикс: {error}"));
                report(generation, "Ошибка загрузки · повторите включение".into());
            }
            _ => {}
        }
    });
}

fn sessions() -> &'static Mutex<HashMap<&'static str, Session>> {
    static SESSIONS: OnceLock<Mutex<HashMap<&'static str, Session>>> = OnceLock::new();
    SESSIONS.get_or_init(Mutex::default)
}

fn path(model: &Model, generation: u64, completed: usize) -> Result<PathBuf> {
    active(generation)?;
    let root = std::env::var_os("MUSIC_MODELS_DIR").map(PathBuf::from)
        .unwrap_or_else(|| crate::config::cache_dir().join("models"));
    let path = root.join(model.name);
    if std::fs::read(&path).is_ok_and(|bytes| verify(&bytes, model)) { return Ok(path); }
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let client = reqwest::blocking::Client::builder().user_agent("music-rust")
        .connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(180))
        .build().map_err(|error| error.to_string())?;
    let mut response = client.get(model.url).send().and_then(|response| response.error_for_status()).map_err(|error| error.to_string())?;
    let mut bytes = Vec::with_capacity(model.size);
    let mut chunk = [0; 65536];
    loop {
        active(generation)?;
        let count = response.read(&mut chunk).map_err(|error| error.to_string())?;
        if count == 0 { break; }
        if bytes.len() + count > model.size { return Err("Превышен размер модели".into()); }
        bytes.extend_from_slice(&chunk[..count]);
        let percent = 100 * (completed + bytes.len()) / (EVENTS.size + VOCALS.size);
        report(generation, format!("Загрузка моделей: {percent}% · 52 МБ"));
    }
    if !verify(&bytes, model) { return Err(format!("Контрольная сумма модели {} не совпала", model.name)); }
    active(generation)?;
    let mut file = tempfile::NamedTempFile::new_in(&root).map_err(|error| error.to_string())?;
    file.write_all(&bytes).and_then(|_| file.as_file().sync_all()).map_err(|error| error.to_string())?;
    file.persist(&path).map_err(|error| error.to_string())?;
    Ok(path)
}

fn prepare(generation: u64) -> Result<()> {
    static ENVIRONMENT: OnceLock<Result<ort::environment::Environment>> = OnceLock::new();
    let mut sessions = sessions().lock().map_err(|error| error.to_string())?;
    let environment = ENVIRONMENT.get_or_init(|| ort::init().build().map_err(|error| error.to_string())).as_ref().map_err(Clone::clone)?;
    let mut completed = 0;
    for model in [&EVENTS, &VOCALS] {
        active(generation)?;
        if !sessions.contains_key(model.name) {
            let path = path(model, generation, completed)?;
            report(generation, "Подготовка моделей…".into());
            let session = Session::builder(environment).map_err(|error| error.to_string())?
                .with_intra_threads(2).map_err(|error| error.to_string())?
                .with_inter_threads(1).map_err(|error| error.to_string())?
                .commit_from_file(path).map_err(|error| error.to_string())?;
            sessions.insert(model.name, session);
        }
        completed += model.size;
    }
    active(generation)
}

fn run<T>(model: &'static Model, operation: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
    if !ready() { return Err("Расширенный автомикс не готов".into()); }
    let mut sessions = sessions().lock().map_err(|error| error.to_string())?;
    active(GENERATION.load(Ordering::Acquire))?;
    operation(sessions.get_mut(model.name).ok_or("Модель не загружена")?)
}

#[derive(Clone, Debug, Default)]
pub(super) struct Tags {
    pub voice: f32,
    pub drums: f32,
    pub moods: [f32; 6],
    pub genre: [f32; 31],
    pub embedding: Vec<f32>,
}

pub(super) fn events(mono: &[f32]) -> Result<Vec<Tags>> {
    run(&EVENTS, |session| {
        let tensor = Tensor::from_array(([mono.len()], mono.to_vec())).map_err(|error| error.to_string())?;
        let outputs = session.run(ort::inputs![tensor]).map_err(|error| error.to_string())?;
        let embeddings = outputs.iter().find_map(|(_,o)| {
            let (shape, data) = o.try_extract_tensor::<f32>().ok()?;
            (shape.last() == Some(&1024) && data.iter().all(|v| v.is_finite())).then(|| data.to_vec())
        });
        for (_, output) in outputs.iter() {
            let Ok((shape, data)) = output.try_extract_tensor::<f32>() else { continue };
            if shape.last() != Some(&521) { continue; }
            if data.iter().any(|value| !value.is_finite() || !(0.0..=1.0001).contains(value)) {
                return Err("Модель вернула некорректные вероятности".into());
            }
            return Ok(data.as_chunks::<521>().0.iter().enumerate().map(|(index,row)| Tags {
                embedding: embeddings.as_ref().and_then(|v| v.get(index*1024..(index+1)*1024))
                    .map_or_else(|| row[132..277].iter().map(|x| x.sqrt()).collect(), |x| x.to_vec()),
                voice: [0, 24, 25, 26, 27, 28, 29, 30, 31, 249].iter().map(|&i| row[i]).fold(0.0_f32, f32::max),
                drums: (156..=173).map(|i| row[i]).fold(0.0_f32, f32::max),
                moods: std::array::from_fn(|i| row[271 + i]),
                genre: std::array::from_fn(|i| row[211 + i]),
            }).collect());
        }
        Err("У модели нет выхода на 521 класс".into())
    })
}

pub(super) fn vocals(magnitude: Vec<f32>, frames: usize) -> Result<Vec<f32>> {
    if magnitude.len() != 2 * 2049 * frames { return Err("Неверный размер спектрограммы".into()); }
    run(&VOCALS, |session| {
        let tensor = Tensor::from_array(([1, 2, 2049, frames], magnitude)).map_err(|error| error.to_string())?;
        let outputs = session.run(ort::inputs![tensor]).map_err(|error| error.to_string())?;
        let (shape, data) = outputs[0].try_extract_tensor::<f32>().map_err(|error| error.to_string())?;
        if shape.as_ref() != [1, 2, 2049, frames as i64] || data.iter().any(|value| !value.is_finite()) {
            return Err("Неверный выход модели вокала".into());
        }
        Ok(data.to_vec())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "downloads and runs the two local models"]
    fn local_models_load_with_verified_weights_and_dynamic_audio_lengths() {
        set_enabled(true);
        let started = std::time::Instant::now();
        while !ready() && started.elapsed() < Duration::from_secs(180) { std::thread::sleep(Duration::from_millis(20)); }
        assert!(ready(), "{}", status());
        let tags = events(&vec![0.0; 48_000]).unwrap();
        assert!(!tags.is_empty() && tags.iter().all(|tag| tag.voice.is_finite()));
        println!("event representation size {}", tags[0].embedding.len());
        assert!(tags.iter().all(|t| t.embedding.len()==1024));
        for frames in [12, 24] {
            let output = vocals(vec![0.0; 2 * 2049 * frames], frames).unwrap();
            assert_eq!(output.len(), 2 * 2049 * frames);
        }
        set_enabled(false);
        assert!(!ready() && events(&[0.0;1600]).is_err());
        set_enabled(true);
        let started = std::time::Instant::now();
        while !ready() && started.elapsed()<Duration::from_secs(10) { std::thread::sleep(Duration::from_millis(20)); }
        assert!(ready(), "{}", status());
        println!("YAMNet: {} windows; UMX-HQ: dynamic 12/24 frames; disable/re-enable verified", tags.len());
    }

    #[test]
    fn ordinary_mode_never_initializes_or_downloads_models() {
        assert!(!ready());
        assert!(sessions().lock().unwrap().is_empty());
        assert!(events(&[0.0; 1600]).is_err());
        assert!(sessions().lock().unwrap().is_empty());
        assert!(status().is_empty());
    }

    #[test]
    fn model_integrity_checks_reject_wrong_size_and_changed_bytes() {
        let test = Model { name: "test", url: "", sha: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", size: 3 };
        assert!(verify(b"abc", &test));
        assert!(!verify(b"ab", &test));
        assert!(!verify(b"abd", &test));
    }
}
