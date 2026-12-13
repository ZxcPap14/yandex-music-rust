use symphonia::core::dsp::{complex::Complex, fft::Fft};

const SIZE: usize = 1024;

pub(crate) struct Harmony {
    frames: Vec<[f32; 12]>,
    hop: f32,
}

impl Harmony {
    pub fn read(samples: &[[f32; 2]], rate: f32) -> Self {
        let fft = Fft::new(SIZE);
        let window: Vec<_> = (0..SIZE).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / SIZE as f32).cos()).collect();
        let mut spectrum = vec![Complex::default(); SIZE];
        let mut magnitudes = vec![0.0; SIZE / 2];
        let mut frames = Vec::new();
        for block in samples.windows(SIZE).step_by(SIZE / 2) {
            let balance: f32 = block.iter().map(|p| p[1] * p[1] - p[0] * p[0]).sum();
            let ch = usize::from(balance > 0.0);
            for ((z, v), w) in spectrum.iter_mut().zip(block).zip(&window) {
                *z = Complex::new(v[ch] * w, 0.0);
            }
            fft.fft_inplace(&mut spectrum);
            for (m, z) in magnitudes.iter_mut().zip(&spectrum) { *m = (z.re * z.re + z.im * z.im).sqrt(); }
            let mut chroma = [0.0; 12];
            let first = (120.0 * SIZE as f32 / rate).ceil() as usize;
            let last = (1600.0 * SIZE as f32 / rate) as usize;
            let bins = &magnitudes[first..=last];
            let average = bins.iter().sum::<f32>() / bins.len() as f32;
            for k in first..=last {
                let (a,b,c) = (magnitudes[k-1], magnitudes[k], magnitudes[k+1]);
                if b < 0.05 || b < average * 4.0 || b <= a || b <= c { continue; }
                let offset = (0.5 * (a - c) / (a - 2.0 * b + c)).clamp(-0.5, 0.5);
                let hz = (k as f32 + offset) * rate / SIZE as f32;
                let note = (69.0 + 12.0 * (hz / 440.0).log2()).round() as usize;
                chroma[note % 12] += b;
            }
            frames.push(chroma);
        }
        Self { frames, hop: SIZE as f32 * 0.5 / rate }
    }

    fn profile(&self, from: f32, to: f32) -> Option<[f32; 12]> {
        let first = (from / self.hop - 1.0).round().max(0.0) as usize;
        let count = ((to - from) / self.hop).ceil().max(1.0) as usize;
        let mut chroma = [0.0; 12];
        let mut tonal = 0;
        let frames = self.frames.get(first..(first + count).min(self.frames.len()))?;
        for frame in frames {
            let sum: f32 = frame.iter().sum();
            if sum < 0.1 { continue; }
            tonal += 1;
            for (acc, v) in chroma.iter_mut().zip(frame) { *acc += v / sum; }
        }
        if tonal < 3 || tonal * 3 < frames.len() { return None; }
        for x in &mut chroma { *x /= tonal as f32; }
        (chroma.iter().copied().fold(0.0, f32::max) > 0.20).then_some(chroma)
    }

    pub fn clashes(&self, from: f32, to: f32, other: &Self, intro: f32, until: f32) -> Option<bool> {
        let left = self.profile(from, to)?;
        let right = other.profile(intro, until)?;
        let mut tension = 0.0;
        let mut consonance = 0.0;
        for i in 0..12 {
            tension += left[i] * (right[(i+1)%12] + right[(i+11)%12] + 0.65 * right[(i+6)%12]);
            consonance += left[i] * (right[i] + 0.65 * (right[(i+5)%12] + right[(i+7)%12]));
        }
        Some(tension > 0.17 && tension > consonance * 1.45)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Key {
    pub tonic: usize,
    pub minor: bool,
    pub confidence: f32,
}

impl Key {
    fn wheel(self) -> usize {
        let major = if self.minor { self.tonic+3 } else { self.tonic };
        (major*7+7)%12+1
    }

    pub fn affinity(self, other: Self) -> f32 {
        let d = self.wheel().abs_diff(other.wheel());
        let delta = d.min(12-d);
        let score = match (delta, self.minor == other.minor) {
            (0,true) => 1.0,
            (0,false) => 0.85,
            (1,true) => 0.74,
            (1,false) => 0.32,
            (2,_) => 0.0,
            _ => -0.5,
        };
        score * self.confidence.min(other.confidence)
    }
}

pub(super) fn key(chroma: &[f32;12]) -> Option<Key> {
    let major = [6.35,2.23,3.48,2.33,4.38,4.09,2.52,5.19,2.39,3.66,2.29,2.88];
    let minor = [6.33,2.68,3.52,5.38,2.60,3.53,2.54,4.75,3.98,2.69,3.34,3.17];
    let mean = chroma.iter().sum::<f32>() / 12.0;
    let norm = chroma.iter().map(|x| (x-mean).powi(2)).sum::<f32>().sqrt();
    if norm < 1e-5 || chroma.iter().filter(|&&x| x>mean*0.8).count()<3 { return None; }
    let mut best = (0.0_f32,0,false);
    let mut second = 0.0_f32;
    for (mode, profile) in [(false,major),(true,minor)] {
        let center = profile.iter().sum::<f32>()/12.0;
        let size = profile.iter().map(|v| (v-center).powi(2)).sum::<f32>().sqrt();
        for tonic in 0..12 {
            let fit = (0..12).map(|i| (chroma[(i+tonic)%12]-mean)*(profile[i]-center)).sum::<f32>()/(size*norm);
            if fit > best.0 { second=best.0; best=(fit,tonic,mode); } else { second=second.max(fit); }
        }
    }
    let confidence = best.0 * ((best.0-second)*6.0).clamp(0.0,1.0);
    (best.0>0.48 && confidence>0.08).then_some(Key { tonic:best.1,minor:best.2,confidence })
}

impl Harmony {
    pub(super) fn distribution(&self, from: f32, to: f32) -> [f32;12] {
        let start = ((from / self.hop).floor() as usize).min(self.frames.len());
        let stop = ((to / self.hop).ceil() as usize).min(self.frames.len());
        let mut sum = [0.0;12];
        for frame in &self.frames[start..stop] {
            let weight = frame.iter().sum::<f32>();
            if weight < 0.1 { continue; }
            for (s,x) in sum.iter_mut().zip(frame) { *s += x / weight; }
        }
        let total = sum.iter().sum::<f32>().max(1.0);
        sum.map(|x| x/total)
    }

    fn chord(&self, start: f32, duration: f32) -> Option<Key> {
        let chroma = self.distribution(start, start+duration);
        let mut top = None;
        let mut best = 0.0;
        for tonic in 0..12 {
            for third in [3,4] {
                let t = chroma[tonic];
                let m = chroma[(tonic+third)%12];
                let f = chroma[(tonic+7)%12];
                let score = t + m + f;
                if score > best && t>0.12 && m>0.075 && f>0.075 && score>0.49 {
                    best = score;
                    top = Some(Key { tonic, minor: third==3, confidence: score });
                }
            }
        }
        top
    }

    pub(super) fn compatibility(&self, start: f32, right: &Self, cue: f32, span: f32, speed: f32, beat: f32) -> f32 {
        let local = key(&self.distribution(start,start+span)).zip(key(&right.distribution(cue,cue+span*speed)));
        let base = local.map_or(0.0, |(x,y)| x.affinity(y));
        let step = beat*2.0;
        let mut matched = 0.0;
        let mut previous: Option<(Key,Key)> = None;
        let count = (span/step).floor() as usize;
        for i in 0..count {
            let t = i as f32 * step;
            let pair = self.chord(start+t,step).zip(right.chord(cue+t*speed,step*speed));
            if let Some((a,b)) = pair {
                matched += a.affinity(b);
                if let Some((p,q)) = previous {
                    if (a.tonic+12-p.tonic)%12 == (b.tonic+12-q.tonic)%12 && a.tonic!=p.tonic {
                        matched += 0.25;
                    }
                }
            }
            previous = pair;
        }
        0.42*base + 0.36*matched/count.max(1) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_modes_transpositions_and_relative_keys() {
        for root in 0..12 {
            let triad = |n:usize, third:usize| {
                let mut v = [0.0;12];
                v[n%12]=0.42;
                v[(n+third)%12]=0.31;
                v[(n+7)%12]=0.27;
                key(&v).unwrap()
            };
            let a = triad(root,4);
            let b = triad(root+9,3);
            assert_eq!((a.tonic,a.minor),(root,false));
            assert_eq!((b.tonic,b.minor),((root+9)%12,true));
            assert_eq!(a.wheel(),b.wheel());
            assert!(a.affinity(b)>a.affinity(triad(root+1,4)));
        }
        assert!(key(&[1.0;12]).is_none());
    }
}
