use rodio::source::SeekError;
use rodio::Source;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
struct Intro {
    pcm: Arc<Vec<f32>>,
    offset: usize,
}
use symphonia::core::{
    audio::SampleBuffer,
    codecs::Decoder as Codec,
    errors::{Error, Result},
    formats::{FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    probe::Hint,
    units::TimeBase,
};

pub(crate) struct Decoder {
    format: Box<dyn FormatReader>,
    codec: Box<dyn Codec>,
    track_id: u32,
    time_base: Option<TimeBase>,
    duration: Option<Duration>,
    samples: Option<SampleBuffer<f32>>,
    offset: usize,
    rate: u32,
    channels: u16,
    ended: bool,
    intro: Option<Intro>,
    // Источник для переигровки при кривом seek у фрагментированного mp4.
    buf: Option<Arc<crate::stream::Buf>>,
}

impl Decoder {
    pub fn new(input: impl MediaSource + 'static) -> Result<Self> {
        Self::build(input, None)
    }

    pub(crate) fn new_buffered(buf: Arc<crate::stream::Buf>) -> Result<Self> {
        Self::build(buf.reader(), Some(buf))
    }

    fn build(input: impl MediaSource + 'static, buf: Option<Arc<crate::stream::Buf>>) -> Result<Self> {
        let stream = MediaSourceStream::new(Box::new(input), Default::default());
        let format = symphonia::default::get_probe().format(&Hint::new(), stream, &Default::default(), &Default::default())?.format;
        let (track, codec) = format.tracks().iter().find_map(|track| {
            let codec = symphonia::default::get_codecs().make(&track.codec_params, &Default::default()).ok()?;
            Some((track, codec))
        }).ok_or(Error::Unsupported("no supported audio track"))?;
        let track_id = track.id;
        let time_base = track.codec_params.time_base;
        // У фрагментированного mp4 (SoundCloud HLS) n_frames = 0: нулевая длительность
        // ломала seek (позиция зажималась в 0), поэтому такое значение считаем отсутствующим.
        let duration = time_base
            .zip(track.codec_params.n_frames)
            .map(|(base, n)| Duration::from(base.calc_time(n)))
            .filter(|d| !d.is_zero());
        let mut source = Self { format, codec, track_id, time_base, duration, samples: None,
            offset: 0, rate: 0, channels: 0, ended: false, intro: None, buf };
        source.fill(None)?;
        Ok(source)
    }

    pub(crate) fn use_duration_hint(&mut self, millis: u32) {
        if self.duration.is_none() && millis > 0 {
            self.duration = Some(Duration::from_millis(u64::from(millis)));
        }
    }

    pub(crate) fn match_tempo(mut self, tempo: crate::crossfade::tempo::Tempo) -> Option<Self> {
        if self.channels > 2 || !(8_000..=96_000).contains(&self.rate) { return None; }
        let channels = usize::from(self.channels);
        let (frames, _) = tempo.frames(self.rate);
        let samples: Vec<_> = self.by_ref().take(frames.checked_mul(channels)?).collect();
        let intro = tempo.render(&samples, self.rate, channels)?;
        self.intro = Some(Intro { pcm: Arc::new(intro), offset: 0 });
        Some(self)
    }

    pub(crate) fn replace_intro(&mut self, mut pcm: Vec<f32>) {
        if let Some(intro) = &self.intro { pcm.extend_from_slice(&intro.pcm[intro.offset..]); }
        self.intro = Some(Intro { pcm: Arc::new(pcm), offset: 0 });
    }

    pub(crate) fn skip_intro(&mut self, seconds: f32) -> bool {
        let count = (seconds * self.rate as f32).round() as usize * usize::from(self.channels);
        let Some(intro) = &mut self.intro else { return false };
        if count >= intro.pcm.len()-intro.offset { return false; }
        intro.offset += count;
        true
    }

    pub(crate) fn preview_intro(&mut self, prepared: &Self) {
        self.intro.clone_from(&prepared.intro);
    }

    fn fill(&mut self, target: Option<u64>) -> Result<()> {
        let mut errors = 0;
        loop {
            let packet = self.format.next_packet()?;
            if packet.track_id() != self.track_id { continue; }
            let pcm = match self.codec.decode(&packet) {
                Ok(pcm) => pcm,
                Err(Error::DecodeError(_)) if errors < 3 => { errors += 1; continue; }
                Err(err) => return Err(err),
            };
            let spec = *pcm.spec();
            let channels = spec.channels.count();
            if channels == 0 || spec.rate == 0 { return Err(Error::DecodeError("invalid audio format")); }
            let skip = target.zip(self.time_base).map_or(0, |(ts, base)| {
                let delta = base.calc_time(ts.saturating_sub(packet.ts()));
                ((delta.seconds as f64 + delta.frac) * f64::from(spec.rate)).round() as usize
            });
            if skip >= pcm.frames() { continue; }
            if self.samples.as_ref().is_none_or(|buf| buf.capacity() < pcm.frames() * channels) {
                self.samples = Some(SampleBuffer::new(pcm.capacity() as u64, spec));
            }
            self.samples.as_mut().unwrap().copy_interleaved_ref(pcm);
            self.rate = spec.rate;
            self.channels = channels as u16;
            self.offset = skip * channels;
            return Ok(());
        }
    }
}

impl Iterator for Decoder {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if let Some(intro) = &mut self.intro {
            if let Some(&sample) = intro.pcm.get(intro.offset) { intro.offset += 1; return Some(sample); }
            self.intro = None;
        }
        if self.offset == self.samples.as_ref()?.samples().len() {
            if self.ended { return None; }
            if let Err(e) = self.fill(None) {
                crate::config::log(format!("audio: ошибка чтения потока: {e}"));
                self.ended = true;
                return None;
            }
        }
        let sample = self.samples.as_ref()?.samples()[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

impl Source for Decoder {
    fn current_frame_len(&self) -> Option<usize> {
        if let Some(intro) = &self.intro { if intro.offset < intro.pcm.len() { return Some(intro.pcm.len() - intro.offset); } }
        self.samples.as_ref().map(|buf| buf.samples().len().saturating_sub(self.offset)).filter(|&n| n > 0)
    }
    fn channels(&self) -> u16 { self.channels }
    fn sample_rate(&self) -> u32 { self.rate }
    fn total_duration(&self) -> Option<Duration> { self.duration }

    fn try_seek(&mut self, position: Duration) -> std::result::Result<(), SeekError> {
        let channels = usize::from(self.channels);
        let channel = self.intro.as_ref().map_or(self.offset % channels, |intro| intro.offset % channels);
        let position = self.duration.map_or(position, |d| position.min(d.saturating_sub(Duration::from_millis(1))));
        let to = SeekTo::Time { time: position.into(), track_id: Some(self.track_id) };
        let map_err = |err| SeekError::Other(Box::new(err));
        let secs = |ts: u64, base: Option<TimeBase>| base.map(|b| {
            let t = b.calc_time(ts);
            t.seconds as f32 + t.frac as f32
        });
        let mut seeked = None;
        let mut ok = false;
        match self.format.seek(SeekMode::Accurate, to) {
            Ok(seek) => {
                let actual = secs(seek.actual_ts, self.time_base);
                let required = secs(seek.required_ts, self.time_base);
                crate::config::log(format!(
                    "seek decoder: pos={:.2}s tb={:?} required={:?} actual={:?}",
                    position.as_secs_f32(), self.time_base, required, actual
                ));
                // symphonia isomp4 на фрагментированном потоке может вернуть Ok и начать с начала.
                if actual.is_none_or(|a| (a - position.as_secs_f32()).abs() <= 1.0) {
                    seeked = Some(seek.required_ts);
                    ok = true;
                } else {
                    crate::config::log("seek decoder: seek уехал мимо цели, переигровка из буфера");
                }
            }
            Err(err) => crate::config::log(format!("seek decoder: format.seek err={err}")),
        }
        self.intro = None;
        if ok {
            self.codec.reset();
            self.offset = self.samples.as_ref().map_or(0, |buf| buf.samples().len());
            self.ended = true;
            let r = self.fill(seeked);
            self.ended = false;
            if r.is_ok() {
                self.offset += channel.min(usize::from(self.channels) - 1);
                return Ok(());
            }
            crate::config::log("seek decoder: fill после seek не удался, переигровка из буфера");
        }
        let Some(buf) = self.buf.clone() else {
            return Err(SeekError::NotSupported { underlying_source: "audio_decoder" });
        };
        let mut fresh = Self::build(buf.reader(), Some(buf)).map_err(map_err)?;
        let ts = fresh.time_base.map(|base| base.calc_timestamp(position.into()));
        if let Some(ts) = ts {
            fresh.fill(Some(ts)).map_err(map_err)?;
        } else {
            // Без time_base не от чего отсчитывать — пропускаем по секундам с известным sample rate.
            let mut skip = (position.as_secs_f64() * f64::from(fresh.rate)).round() as usize * usize::from(fresh.channels);
            while skip > 0 && fresh.offset < fresh.samples.as_ref().map_or(0, |b| b.samples().len()) {
                let have = fresh.samples.as_ref().unwrap().samples().len();
                let take = skip.min(have - fresh.offset);
                fresh.offset += take;
                skip -= take;
                if fresh.offset == have && fresh.fill(None).is_err() {
                    break;
                }
            }
            if skip > 0 {
                return Err(SeekError::Other(Box::new(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "seek не дошёл до позиции",
                ))));
            }
        }
        self.format = fresh.format;
        self.codec = fresh.codec;
        self.track_id = fresh.track_id;
        self.time_base = fresh.time_base;
        if fresh.duration.is_some() {
            self.duration = fresh.duration;
        }
        self.samples = fresh.samples;
        self.offset = fresh.offset;
        self.rate = fresh.rate;
        self.channels = fresh.channels;
        self.ended = false;
        self.buf = fresh.buf;
        Ok(())
    }
}
