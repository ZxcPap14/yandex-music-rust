#[derive(Clone, Copy)]
struct Stage {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Stage {
    fn new(rate: u32, hz: f64, q: f64, shelf: bool) -> Self {
        let w = (std::f64::consts::PI * hz / f64::from(rate)).tan();
        let k = w / q;
        let f = w*w;
        let d = 1.0 + k + f;
        let h = 10.0_f64.powf(3.999843854 / 20.0);
        let m = k * h.powf(0.499666774);
        let b = if shelf { [(h+m+f)/d, 2.0*(f-h)/d, (h-m+f)/d] } else { [1.0,-2.0,1.0] };
        Self { b, a: [2.0*(f-1.0)/d, (1.0-k+f)/d], z: [0.0;2] }
    }

    fn sample(&mut self, x: f64) -> f64 {
        let y = self.b[0]*x + self.z[0];
        self.z = [self.b[1]*x - self.a[0]*y + self.z[1], self.b[2]*x-self.a[1]*y];
        y
    }
}

pub(super) struct Loudness {
    pub integrated: f32,
    pub spread: f32,
    pub blocks: Vec<f32>,
}

pub(super) fn measure(samples: &[f32], rate: u32, channels: usize) -> Option<Loudness> {
    let mut shelf = [Stage::new(rate,1681.97445,0.707175237,true);2];
    let mut cut = [Stage::new(rate,38.13547,0.500327037,false);2];
    let hop = rate as usize / 10;
    let powers: Vec<_> = samples.chunks_exact(hop*channels).map(|part| {
        let mut sum = 0.0;
        for (i,&sample) in part.iter().enumerate() {
            let ch = i % channels;
            let y = cut[ch].sample(shelf[ch].sample(f64::from(sample)));
            sum += y*y;
        }
        (sum / hop as f64) as f32
    }).collect();
    let db = |p: f32| -0.691 + 10.0*p.max(1.0e-12).log10();
    let energy: Vec<_> = powers.windows(4).map(|s| s.iter().sum::<f32>() * 0.25).collect();
    let blocks = energy.iter().map(|&x| db(x)).collect();
    let mut audible: Vec<_> = energy.into_iter().filter(|&p| db(p) >= -70.0).collect();
    if audible.is_empty() { return None; }
    let mean = |p: &[f32]| p.iter().sum::<f32>() / p.len() as f32;
    let threshold = mean(&audible) * 0.1;
    audible.retain(|&p| p >= threshold);
    audible.sort_by(f32::total_cmp);
    let spread = db(audible[audible.len()*9/10]) - db(audible[audible.len()/10]);
    Some(Loudness { integrated: db(mean(&audible)), spread, blocks })
}

fn bank() -> [[f32;24];3] {
    std::array::from_fn(|i| {
        let mut taps = std::array::from_fn(|j| {
            let t = j as f64 - 11.0 - (i+1) as f64 / 4.0;
            let x = t * std::f64::consts::PI;
            (x.sin()/x * (0.42 + 0.5*(x/12.0).cos() + 0.08*(x/6.0).cos())) as f32
        });
        let sum = taps.iter().sum::<f32>();
        for x in &mut taps { *x /= sum; }
        taps
    })
}

pub(super) fn peaks(pcm: &[f32], channels: usize, window: usize) -> Vec<f32> {
    let taps = bank();
    let mut peaks = vec![0.0_f32; pcm.len().div_ceil(window)];
    let frames = pcm.len()/channels;
    for ch in 0..channels {
        let mut padded = vec![0.0;frames+23];
        for (dst,s) in padded[11..].iter_mut().zip(pcm.chunks_exact(channels)) { *dst = s[ch]; }
        for (i,signal) in padded.windows(24).enumerate() {
            let peak = &mut peaks[i*channels/window];
            *peak = peak.max(signal[11].abs());
            for phase in &taps {
                let value = signal.iter().zip(phase).map(|(x,w)| x*w).sum::<f32>();
                *peak = peak.max(value.abs());
            }
        }
    }
    peaks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loudness_uses_both_channels_and_gates_silence() {
        let mut mono: Vec<_> = (0..96_000).map(|i| (std::f32::consts::TAU * (i%48) as f32/48.0).sin()*0.1).collect();
        let level = measure(&mono,48000,1).unwrap().integrated;
        assert!((level+23.0).abs()<0.2,"{level}");
        let stereo: Vec<_> = mono.iter().flat_map(|x| [*x,-*x]).collect();
        assert!((measure(&stereo,48000,2).unwrap().integrated-level-3.01).abs()<0.02);
        mono.resize(480000,0.0);
        assert!((measure(&mono,48000,1).unwrap().integrated-level).abs()<0.6);
        assert!(measure(&[0.0;48000],48000,1).is_none());
    }

    #[test]
    fn intersample_overs_are_detected_and_reduced_in_stereo() {
        let mut pcm: Vec<_> = (0..16000).flat_map(|i| [if i%4<2 {0.86} else {-0.86},0.1]).collect();
        let peak = |p: &[f32]| peaks(p,2,960).into_iter().fold(0.0_f32,f32::max);
        assert!(peak(&pcm)>1.16);
        super::super::advanced::limit(&mut pcm,48000,2);
        assert!(peak(&pcm)<1.0);
    }
}
