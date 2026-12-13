use super::advanced::Style;

#[derive(Clone, Copy, Default)]
struct Band {
    voice: f32,
    bass: f32,
    attack: f32,
    level: f32,
}

struct Profile {
    bins: Vec<Band>,
    hop: f32,
    voice: f32,
    level: f32,
    bass: f32,
    transient: f32,
}

impl Profile {
    fn read(audio: &[f32], vocals: &[f32], beds: &[f32], rate: u32, channels: usize) -> Self {
        let frames = (rate as usize / 40).max(1);
        let alpha = 1.0 - (-std::f32::consts::TAU * 150.0 / rate as f32).exp();
        let mut low = [0.0; 2];
        let mut previous = [0.0; 2];
        let mut bins = Vec::new();
        for (index, block) in audio.chunks(frames * channels).enumerate() {
            let mut bin = Band::default();
            for (j, &sample) in block.iter().enumerate() {
                let i = index * frames * channels + j;
                let ch = j % channels;
                let bed = sample - vocals[i];
                let drum = bed - beds[i];
                low[ch] += alpha * (bed - low[ch]);
                bin.bass += low[ch].powi(2);
                bin.voice += vocals[i].powi(2);
                bin.attack += (drum - previous[ch]).powi(2);
                bin.level += (sample - low[ch]).powi(2) + 0.22 * low[ch].powi(2);
                previous[ch] = drum;
            }
            let rms = |sum: f32| (sum / block.len() as f32).sqrt();
            bins.push(Band { voice: rms(bin.voice), bass: rms(bin.bass), attack: rms(bin.attack), level: rms(bin.level) });
        }
        let reference = |f: fn(&Band) -> f32| {
            let mut values: Vec<_> = bins.iter().map(f).collect();
            let index = values.len() * 3 / 4;
            *values.select_nth_unstable_by(index, f32::total_cmp).1
        };
        Self {
            voice: reference(|b| b.voice),
            level: reference(|b| b.level),
            bass: reference(|b| b.bass),
            transient: reference(|b| b.attack),
            hop: frames as f32 / rate as f32,
            bins,
        }
    }

    fn mean(&self, at: f32, radius: f32, f: fn(&Band) -> f32) -> f32 {
        let first = ((at - radius) / self.hop) as usize;
        let last = (((at + radius) / self.hop).ceil() as usize).min(self.bins.len());
        if first >= last { return 0.0; }
        self.bins[first..last].iter().map(f).sum::<f32>() / (last - first) as f32
    }

    fn singing(&self, t: f32) -> f32 {
        (self.mean(t, 0.085, |b| b.voice) / self.voice.max(0.16 * self.level).max(0.012)).min(1.5)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Arrangement {
    pub voice_out: f32,
    pub voice_in: f32,
    pub voice_fade: f32,
    pub drum_center: f32,
    pub drum_width: f32,
    pub bass_center: f32,
    pub bass_width: f32,
    pub filter: bool,
    pub echo: f32,
    pub gain: f32,
    pub style: Style,
}

pub(super) struct Deck<'a> {
    pub pcm: &'a [f32],
    pub vocals: &'a [f32],
    pub harmonic: &'a [f32],
}

impl super::bridge::Bridge {
    pub(super) fn arrange(self, left: Deck<'_>, right: Deck<'_>, rate: u32, channels: usize) -> Arrangement {
        let a = Profile::read(left.pcm, left.vocals, left.harmonic, rate, channels);
        let b = Profile::read(right.pcm, right.vocals, right.harmonic, rate, channels);
        let beat = self.period;
        let length = self.length;
        let cut = self.cut;
        let locked = self.locked;
        let strength_a = a.voice / a.level.max(0.01);
        let strength_b = b.voice / b.level.max(0.01);
        let target = match self.style {
            Style::VocalA => 0.68,
            Style::VocalB => 0.32,
            _ => 0.50,
        };
        let mut best = f32::NEG_INFINITY;
        let mut voices = (cut, cut);
        let stride = a.hop * 2.0;
        for i in (0.18 * length / stride).ceil() as usize..=(0.82 * length / stride) as usize {
            let exit = i as f32 * stride;
            let gap = beat.min(length * 0.1);
            let stop = a.singing(exit - 0.23) - a.singing(exit + 0.12);
            for j in 0..=(gap / stride) as usize {
                let entry = exit + j as f32 * stride;
                if entry > length * 0.84 { break; }
                let opens = b.singing(entry + 0.23) - b.singing(entry - 0.12);
                let center = 0.5 * (exit + entry);
                let distance = ((center - cut) / beat).abs();
                let phase = (distance - distance.round()).abs();
                let tempo_cost = self.tempo.map_or(0.0, |tempo| {
                    let change = (tempo.end_ratio - 1.0).abs();
                    change * (a.singing(exit - 0.35) * center / length
                        + b.singing(entry + 0.35) * (1.0 - center / length))
                });
                let penalty = (center / length - target).abs() * 1.6 + (entry - exit) / beat * 0.28 + tempo_cost;
                let score = 0.38 * (stop + opens) - 0.80 * (a.singing(exit) + b.singing(entry))
                    - penalty - 0.20 * phase;
                if score > best {
                    best = score;
                    voices = (exit, entry);
                }
            }
        }
        let (voice_out, voice_in) = voices;
        let voice_fade = if a.singing(voice_out) + b.singing(voice_in) < 0.50 {
            (beat * 1.25).clamp(0.56, 0.95)
        } else { beat * 1.65 };
        let voice_fade = voice_fade.clamp(0.56, 1.25).min(length * 0.28);
        let transition = |low: bool| {
            let power = |p: &Profile, t: f32| {
                if low { p.mean(t, beat * 0.36, |x| x.bass) / p.bass.max(0.012) }
                else { p.mean(t, beat * 0.36, |x| x.attack) / p.transient.max(0.003) }
            };
            let mut choice = cut;
            let mut best = f32::NEG_INFINITY;
            for step in -4_i32..=4 {
                let t = self.beat_at(step);
                if t < length * 0.29 || t > length * 0.71 { continue; }
                let before = power(&a, t - beat * 0.5).min(1.8);
                let after = power(&b, t + beat * 0.5).min(1.8);
                let opening = after - power(&b, t - beat * 0.5);
                let release = before - power(&a, t + beat * 0.5);
                let separation = ((t - voice_in).abs() / beat).min(1.0);
                let score = before.min(after) + 0.40 * opening + 0.28 * release + 0.14 * separation
                    - 0.15 * step.abs() as f32 - 0.16 * (step % 2).abs() as f32;
                if score > best { best = score; choice = t; }
            }
            choice
        };
        let bass_center = transition(true);
        let drum_center = transition(false);
        let fit = |center: f32, width: f32| width.min(1.94 * center.min(length - center));
        let drum_width = if locked { self.width } else { (beat * 3.0).clamp(1.25, 2.2) };
        let bass_width = beat * if self.clash || !locked { 2.0 } else if a.bass.min(b.bass) > 0.10 { 3.5 } else { 5.0 };
        let filter = !locked || self.clash || matches!(self.style, Style::FilterReverb);
        let style = if filter { Style::FilterReverb }
            else if strength_a > 0.16 && voice_out > drum_center + beat { Style::VocalA }
            else if strength_b > 0.16 && voice_in < drum_center - beat { Style::VocalB }
            else if a.bass.min(b.bass) > 0.025 { Style::BassSwap }
            else { Style::BeatFade };
        let echo = if filter || style == Style::BeatFade { 0.13 } else if voice_in - voice_out > 0.18 { 0.085 } else { 0.035 };
        let gain = if a.level.min(b.level) > 0.005 { (a.level / b.level).clamp(0.67, 1.5) } else { 1.0 };
        Arrangement {
            voice_out, voice_in, voice_fade, drum_center, drum_width: fit(drum_center, drum_width),
            bass_center, bass_width: fit(bass_center, bass_width), filter, echo, gain, style,
        }
    }
}
