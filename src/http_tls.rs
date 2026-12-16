//! Выбор TLS для HTTP-клиентов.
//!
//! На Windows в сборку добавлен native-tls (Schannel) — он нужен прямым запросам к
//! googlevideo, где rustls на сетях с DPI/zapret нестабилен. Чтобы остальные сервисы
//! (Яндекс, SoundCloud, Innertube) не меняли поведение, их клиенты явно остаются на rustls.

pub fn builder() -> reqwest::blocking::ClientBuilder {
    #[cfg(windows)]
    {
        reqwest::blocking::Client::builder().use_rustls_tls()
    }
    #[cfg(not(windows))]
    {
        reqwest::blocking::Client::builder()
    }
}
