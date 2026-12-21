//! Android-заглушка ONNX-моделей расширенного автомикса: `ort` на Android не собирается,
//! классический кроссфейд (`crossfade::analysis`) работает без моделей.

type Result<T> = std::result::Result<T, String>;

pub(crate) fn ready() -> bool {
    false
}

pub(crate) fn status() -> String {
    "Расширенный автомикс недоступен на Android".into()
}

pub(crate) fn set_enabled(_enabled: bool) {}

#[derive(Clone, Debug, Default)]
pub(super) struct Tags {
    pub voice: f32,
    pub drums: f32,
    pub moods: [f32; 6],
    pub genre: [f32; 31],
    pub embedding: Vec<f32>,
}

pub(super) fn events(_mono: &[f32]) -> Result<Vec<Tags>> {
    Err("Расширенный автомикс недоступен на Android".into())
}

pub(super) fn vocals(_magnitude: Vec<f32>, _frames: usize) -> Result<Vec<f32>> {
    Err("Расширенный автомикс недоступен на Android".into())
}
