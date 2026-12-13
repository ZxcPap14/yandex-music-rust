#[derive(Clone, Copy, Debug)]
pub(crate) struct Tempo {
    pub ratio: f32,
    pub end_ratio: f32,
    pub hold: f32,
    pub release: f32,
}

fn attack_window(old: &[f32], new: &[f32], channels: usize) -> (usize,usize) {
    let n=old.len()/channels;
    let width=n/10;
    if width<2 { return (0,n); }
    let attack = |audio:&[f32]| {
        let mut last=0.0;
        let mut point=(0,0.0);
        for (i,block) in audio.chunks_exact(width*channels).enumerate() {
            let power=block.iter().map(|x| x*x).sum::<f32>()/block.len() as f32;
            let burst=power-5.0*last;
            if (2..=7).contains(&i) && burst>point.1 { point=(i*width,burst); }
            last=power;
        }
        point
    };
    let (a,x)=attack(old);
    let (b,y)=attack(new);
    if x.max(y)<0.012 { return (0,n); }
    if x>y*1.6 || (x>=y && a.abs_diff(b)>width) {
        ((a+width).min(n-width),n)
    } else if y>x*1.6 || a.abs_diff(b)>width {
        (0,b.max(width))
    } else { (0,n) }
}

impl Tempo {
    pub fn media_time(self, output: f32) -> f32 {
        let ramp = (output-self.hold).clamp(0.0,self.release);
        self.ratio*output.min(self.hold)+ramp*(self.ratio+0.5*(self.end_ratio-self.ratio)*ramp/self.release)
            +(output-self.hold-self.release).max(0.0)*self.end_ratio
    }

    pub fn after(self, output: f32) -> Option<Self> {
        if output < self.hold { return Some(Self { hold: self.hold-output, ..self }); }
        let elapsed = output-self.hold;
        if elapsed >= self.release {
            return (self.end_ratio != 1.0).then_some(Self { ratio: self.end_ratio, end_ratio: self.end_ratio, hold: 0.0, release: 1.0 });
        }
        Some(Self { ratio: self.ratio+(self.end_ratio-self.ratio)*elapsed/self.release, hold: 0.0, release: self.release-elapsed, ..self })
    }

    pub fn output_time(self, media: f32) -> f32 {
        let mut low = 0.0;
        let mut high = media.max(0.0)/self.ratio.min(self.end_ratio).max(0.001);
        for _ in 0..32 {
            let center = (low+high)*0.5;
            if self.media_time(center)<media { low = center; } else { high = center; }
        }
        (low+high)*0.5
    }

    pub fn frames(self, rate: u32) -> (usize, usize) {
        let padding = if self.end_ratio == 1.0 { 0.09 } else { 0.0 };
        let output = ((self.hold + self.release + padding) * rate as f32).ceil() as usize;
        let input = (self.media_time(output as f32 / rate as f32) * rate as f32).round() as usize;
        (input, output)
    }

    pub fn render(self, pcm: &[f32], rate: u32, channels: usize) -> Option<Vec<f32>> {
        let (input, output) = self.frames(rate);
        if channels == 0 || channels > 2 || pcm.len() != input * channels { return None; }
        let hop = (rate as usize * 20 / 1000).max(1);
        let search = rate as usize * 6 / 1000;
        if input.min(output) < hop * 5 { return None; }
        let mut audio = vec![0.0; output * channels];
        audio[..2 * hop * channels].copy_from_slice(&pcm[..2 * hop * channels]);
        let window: Vec<_> = (0..=hop).map(|i| {
            let x = i as f32 / hop as f32;
            x * x * (3.0 - 2.0 * x)
        }).collect();
        let stride = (rate as usize / 6000).max(1);
        let mut next = hop;
        while next < output {
            let count = (output - next).min(2 * hop);
            let tail = self.end_ratio == 1.0 && output-next <= 4*hop;
            let center = if tail { input - (output - next) } else {
                (self.media_time(next as f32 / rate as f32) * rate as f32).round() as usize
            }.min(input - count);
            let mut source = center;
            if !tail {
                let min = center.saturating_sub(search);
                let max = (center + search).min(input - count);
                let score = |at: usize| {
                    let (mut dot, mut energy) = (0.0, 0.000000001);
                    for i in (0..count.min(hop)).step_by(stride) {
                        for ch in 0..channels {
                            let a = pcm[(at + i) * channels + ch];
                            dot += a * audio[(next + i) * channels + ch];
                            energy += a * a;
                        }
                    }
                    dot / energy.sqrt() - 0.00001 * at.abs_diff(center) as f32 / search.max(1) as f32
                };
                let mut best = score(center);
                for at in (min..=max).step_by(stride) {
                    let s = score(at);
                    if s > best { source = at; best = s; }
                }
                for at in source.saturating_sub(stride).max(min)..=(source + stride).min(max) {
                    let s = score(at);
                    if s > best { source = at; best = s; }
                }
            }
            let overlap=count.min(hop);
            let (lo,hi) = attack_window(&audio[next*channels..(next+overlap)*channels],
                &pcm[source*channels..(source+overlap)*channels],channels);
            for i in 0..overlap {
                let fade = window[(i.saturating_sub(lo)*hop/(hi-lo)).min(hop)];
                for ch in 0..channels {
                    let old = &mut audio[(next + i) * channels + ch];
                    *old += fade * (pcm[(source + i) * channels + ch] - *old);
                }
            }
            if count > hop {
                audio[(next + hop) * channels..(next + count) * channels]
                    .copy_from_slice(&pcm[(source + hop) * channels..(source + count) * channels]);
            }
            next += hop;
        }
        Some(audio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_protects_an_isolated_stereo_attack() {
        let silence=[0.0;400];
        let mut hit=silence;
        hit[160..200].fill(0.9);
        assert_eq!(attack_window(&silence,&hit,2),(0,80));
        assert_eq!(attack_window(&hit,&silence,2),(100,200));
        assert_eq!(attack_window(&hit,&hit,2),(0,200));
        assert_eq!(attack_window(&silence,&silence,2),(0,200));
    }

    #[test]
    fn trimming_a_prepared_transition_keeps_the_media_clock_continuous() {
        let tempo = Tempo { ratio: 1.12, end_ratio: 1.0, hold: 8.0, release: 3.0 };
        for skip in [0.0, 0.02, 2.0, 8.0, 9.5, 11.0, 15.0] {
            for t in [0.0, 0.1, 2.0, 15.0] {
                let expected = tempo.media_time(skip+t)-tempo.media_time(skip);
                let actual = tempo.after(skip).map_or(t, |next| next.media_time(t));
                assert!((actual-expected).abs()<0.00001, "skip {skip}, elapsed {t}");
            }
        }
    }

    #[test]
    fn both_decks_follow_one_accelerating_or_decelerating_grid_and_finish_at_native_incoming_speed() {
        let rate = 44_100;
        for (left,right) in [(102.0,125.0),(125.0,102.0),(90.0,125.0)] {
            let length = 9.537;
            let ratio = left/right;
            let curves = [Tempo { ratio: 1.0, end_ratio: 1.0/ratio, hold: 0.0, release: length },
                Tempo { ratio, end_ratio: 1.0, hold: 0.0, release: length }];
            let mut tracks = Vec::new();
            for (curve,bpm) in curves.into_iter().zip([left,right]) {
                let (input,_) = curve.frames(rate);
                let native: Vec<_> = (0..input).flat_map(|i| {
                    let t = i as f32/rate as f32;
                    let phase = (t*bpm/60.0).fract()*60.0/bpm;
                    let kick = 0.65*(-phase*50.0).exp()*(std::f32::consts::TAU*73.0*phase).sin();
                    let tone = 0.16*(std::f32::consts::TAU*440.0*t).sin();
                    [kick+tone,kick-tone]
                }).collect();
                let rendered = curve.render(&native,rate,2).unwrap();
                let cycles = (rate as usize..rate as usize*9).filter(|&i| {
                    rendered[2*i]-rendered[2*i+1]<0.0 && rendered[2*i+2]-rendered[2*i+3]>=0.0
                }).count();
                assert!((cycles as f32/8.0-440.0).abs()<2.0,"{left}/{right}: pitch {}",cycles as f32/8.0);
                if curve.end_ratio==1.0 { assert_eq!(&rendered[rendered.len()-800..],&native[native.len()-800..]); }
                tracks.push(rendered);
            }
            for beat in 1..16 {
                let at = curves[0].output_time(beat as f32*60.0/left);
                assert!((curves[1].media_time(at)-beat as f32*60.0/right).abs()<0.00002);
                assert!((curves[0].output_time(curves[0].media_time(at))-at).abs()<0.00002);
                let target = (at*rate as f32).round() as usize;
                let radius = rate as usize/12;
                let mut hits = Vec::new();
                for track in &tracks {
                    let (actual,_) = (target-radius..target+radius).step_by(24).map(|i| {
                        let energy: f32 = (i..i+220).map(|n| (track[2*n]+track[2*n+1]).powi(2)).sum();
                        (i,energy)
                    }).max_by(|a,b| a.1.total_cmp(&b.1)).unwrap();
                    assert!(actual.abs_diff(target)<rate as usize/25,"{left}/{right}: grid error {}",actual.abs_diff(target));
                    hits.push(actual);
                }
                assert!(hits[0].abs_diff(hits[1])<rate as usize/30,"{left}/{right}: decks drift {}",hits[0].abs_diff(hits[1]));
            }
            assert!((curves[1].media_time(length+2.0)-curves[1].media_time(length+1.0)-1.0).abs()<0.00001);
        }
    }

    #[test]
    fn locks_repeated_drums_preserves_pitch_stereo_and_rejoins_the_recording() {
        let rate = 44_100;
        for native_bpm in [80.0, 90.0, 105.0, 116.0, 125.0, 139.0, 160.0, 170.0] {
            let tempo = Tempo { ratio: 120.0 / native_bpm, end_ratio: 1.0, hold: 6.0, release: 2.0 };
            let (input, output) = tempo.frames(rate);
            let mut native = Vec::with_capacity(input * 2);
            for i in 0..input {
                let t = i as f32 / rate as f32;
                let phase = (t * native_bpm / 60.0).fract() * 60.0 / native_bpm;
                let kick = 0.75 * (-phase * 50.0).exp() * (std::f32::consts::TAU * 73.0 * phase).sin();
                let tone = 0.18 * (std::f32::consts::TAU * 440.0 * t).sin();
                native.extend([kick + tone, kick - tone]);
            }
            let mix = tempo.render(&native, rate, 2).unwrap();
            assert_eq!(mix.len(), output * 2);
            let chord = |i: usize| (mix[2*i] - mix[2*i+1]) * 0.5;
            let cycles = (rate as usize..rate as usize * 5).filter(|&i| chord(i) < 0.0 && chord(i+1) >= 0.0).count();
            assert!((cycles as f32 / 4.0 - 440.0).abs() < 2.0, "cycles {cycles}");
            for beat in 2..12 {
                let target = (rate as usize * beat) / 2;
                let radius = rate as usize / 12;
                let (actual, _) = (target-radius..target+radius).step_by(24).map(|i| {
                    let energy: f32 = (i..i+220).map(|n| (mix[2*n] + mix[2*n+1]).powi(2)).sum();
                    (i,energy)
                }).max_by(|a,b| a.1.total_cmp(&b.1)).unwrap();
                assert!(actual.abs_diff(target) < rate as usize / 32, "beat {beat}, error {} frames", actual.abs_diff(target));
            }
            assert_eq!(&mix[mix.len()-800..], &native[native.len()-800..]);
            assert!(mix.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
            assert!((tempo.media_time(10.0) - tempo.media_time(9.0) - 1.0).abs() < 0.00001);
        }
    }
}
