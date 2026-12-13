use super::{advanced::Style, arrangement::Deck, tempo::Tempo, Plan};

#[derive(Clone, Copy, Debug)]
pub(super) struct Bridge {
    pub(super) length: f32,
    pub(super) cut: f32,
    pub(super) width: f32,
    pub(super) period: f32,
    pub(super) style: Style,
    pub(super) clash: bool,
    pub(super) locked: bool,
    pub(super) tempo: Option<Tempo>,
}

pub(super) fn plan(plan: &Plan, style: Style) -> Option<Bridge> {
    let length = plan.end - plan.start;
    if length < 2.0 { return None; }
    let period = plan.beat.or(plan.incoming_beat).unwrap_or(0.5);
    let locked = plan.beat.is_some() && plan.incoming_beat.is_some() && !plan.tempo_mismatch;
    let cut = plan.lead_in + (length - plan.lead_in) * plan.mix.swap;
    let cut = cut.clamp(length * 0.26, length * 0.74);
    let tempo = plan.outgoing_tempo;
    let width = (period * 8.0).min(length * 0.70).min(5.2);
    Some(Bridge { length, cut, width, period, style, clash: plan.key_clash, locked, tempo })
}

fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x-a)/(b-a)).clamp(0.0,1.0);
    t*t*(3.0-2.0*t)
}

fn balance(result: &mut [f32], a: &[f32], b: &[f32], rate: u32, channels: usize, length: f32, incoming: f32) {
    let frames = (rate as usize / 20).max(1);
    let step = frames * channels;
    let hop = frames as f32 / rate as f32;
    let energy = |pcm: &[f32]| {
        let mut low = [0.0; 2];
        let alpha = 1.0 - (-std::f32::consts::TAU * 130.0 / rate as f32).exp();
        let mut sum = 0.0_f64;
        let mut values = vec![0.0];
        for block in pcm.chunks(step) {
            for (i, &v) in block.iter().enumerate() {
                let x = &mut low[i % channels];
                *x += alpha * (v - *x);
                sum += f64::from((v - *x).powi(2) + 0.20 * x.powi(2));
            }
            values.push(sum);
        }
        values
    };
    let left = energy(a);
    let right = energy(b);
    let output = energy(result);
    let power = |data: &[f64], i: usize, radius: usize| {
        let start = i.saturating_sub(radius);
        let end = (i + radius).min(data.len() - 1);
        ((data[end] - data[start]) / ((end - start) * step).max(1) as f64) as f32
    };
    let mut gains = Vec::with_capacity(output.len());
    for i in 0..output.len() {
        let t = (i as f32 * hop / length).min(1.0);
        let weight = smooth(0.10, 0.90, t);
        let b_gain = incoming + (1.0 - incoming) * smooth(0.40, 1.0, t);
        let target = power(&left, i, 9) * (1.0 - weight) + power(&right, i, 9) * b_gain * b_gain * weight;
        let actual = power(&output, i, 5);
        let correction = ((target + 0.0004) / (actual + 0.0004)).powf(0.36).clamp(0.78, 1.36);
        gains.push(correction);
    }
    let at = |i: usize| {
        let from = i.saturating_sub(3);
        let to = (i + 4).min(gains.len());
        gains[from..to].iter().sum::<f32>() / (to - from) as f32
    };
    for (i, block) in result.chunks_mut(step).enumerate() {
        let (start, end) = (at(i), at(i+1));
        for (frame, samples) in block.chunks_exact_mut(channels).enumerate() {
            let frac = frame as f32 / frames as f32;
            let t = (i as f32 + frac) * hop / length;
            let envelope = smooth(0.0, 0.16, t) * (1.0 - smooth(0.82, 1.0, t));
            let gain = 1.0 + envelope * (start + (end - start) * frac - 1.0);
            for sample in samples { *sample *= gain; }
        }
    }
}

impl Bridge {
    pub(super) fn beat_at(self, step: i32) -> f32 {
        let offset = step as f32 * self.period;
        self.tempo.map_or(self.cut + offset, |curve| {
            curve.output_time(curve.media_time(self.cut) + offset)
        })
    }

    pub fn render(self, a: &[f32], b: &[f32], vocals: (&[f32],&[f32]), beds: (&[f32],&[f32]), rate: u32, channels: usize) -> Result<(Vec<f32>,Style),String> {
        if a.is_empty() || rate == 0 || !(1..=2).contains(&channels) || self.length <= 0.0 { return Err("Неверные параметры сведения".into()); }
        if [b.len(),vocals.0.len(),vocals.1.len(),beds.0.len(),beds.1.len()].iter().any(|&n| n != a.len()) || !a.len().is_multiple_of(channels) {
            return Err("Несовместимые слои сведения".into());
        }
        let mix = self.arrange(
            Deck { pcm: a, vocals: vocals.0, harmonic: beds.0 },
            Deck { pcm: b, vocals: vocals.1, harmonic: beds.1 },
            rate, channels,
        );
        #[cfg(test)]
        println!("arrangement {mix:?}");
        let alpha = |hz: f32| 1.0-(-std::f32::consts::TAU*hz/rate as f32).exp();
        let bass_alpha = alpha(160.0);
        let mut bass_a = [0.0;2];
        let mut bass_b = [0.0;2];
        let mut harmonic_bass_a = [0.0;2];
        let mut harmonic_bass_b = [0.0;2];
        let mut echo = vec![0.0; a.len()];
        let delays = [0.0297,0.0371,0.0411,0.0437];
        let mut reverb: Vec<Vec<f32>> = delays.iter().map(|delay| vec![0.0;(rate as f32*delay).round().max(1.0) as usize*channels]).collect();
        let mut positions = [0;4];
        let mut filtered_a = [0.0;2];
        let mut result = Vec::with_capacity(a.len());
        for frame in 0..a.len()/channels {
            let time = frame as f32/rate as f32;
            let t = time/self.length;
            let fade = |center: f32, width: f32| smooth(center - width * 0.5, center + width * 0.5, time);
            let power = |value: f32| {
                let (enter, leave) = (value * std::f32::consts::FRAC_PI_2).sin_cos();
                (leave, enter)
            };
            let (drum_a, drum_b) = power(fade(mix.drum_center, mix.drum_width));
            let (bass_out, bass_in) = power(fade(mix.bass_center, mix.bass_width));
            let main = smooth(0.0,1.0,t);
            let finish = smooth(0.78,1.0,t);
            let gain_b = mix.gain + (1.0 - mix.gain) * smooth(0.40, 1.0, t);
            let voice_a = 1.0 - fade(mix.voice_out - mix.voice_fade * 0.08, mix.voice_fade);
            let voice_b = fade(mix.voice_in + mix.voice_fade * 0.08, mix.voice_fade);
            let harmonic_width = if self.clash { (self.period * 2.0).min(self.length * 0.42) } else { self.length * 0.94 };
            let center = if self.clash { mix.bass_center } else { self.length * 0.50 };
            let (harmonic_a, harmonic_b) = power(fade(center, harmonic_width));
            let filter_alpha = alpha((18_000.0*0.055_f32.powf(main)).min(rate as f32*0.4));
            let delay = self.period * 0.5;
            let delayed = self.tempo.map_or(time - delay, |curve| {
                let slope = (curve.end_ratio - curve.ratio) / curve.release;
                let media = curve.media_time(time) - delay;
                if media <= 0.0 { return -1.0; }
                2.0 * media / (curve.ratio + (curve.ratio.powi(2) + 2.0 * slope * media).max(0.0).sqrt())
            });
            let cursor = delayed * rate as f32;
            let send = smooth(mix.voice_out - self.period * 1.5, mix.voice_out, time)
                * (1.0 - smooth(mix.voice_in, mix.voice_in + self.period, time));
            let wet_gain = (mix.echo + 0.10 * send) * smooth(0.0,0.25,t) * (1.0-finish);
            for ch in 0..channels {
                let i = frame*channels+ch;
                let x = a[i]-vocals.0[i];
                let y = b[i]-vocals.1[i];
                bass_a[ch] += bass_alpha*(x-bass_a[ch]);
                bass_b[ch] += bass_alpha*(y-bass_b[ch]);
                harmonic_bass_a[ch] += bass_alpha*(beds.0[i]-harmonic_bass_a[ch]);
                harmonic_bass_b[ch] += bass_alpha*(beds.1[i]-harmonic_bass_b[ch]);
                let ha = beds.0[i]-harmonic_bass_a[ch];
                let hb = beds.1[i]-harmonic_bass_b[ch];
                let drums_a = x-bass_a[ch]-ha;
                let drums_b = y-bass_b[ch]-hb;
                let at = cursor as usize * channels + ch;
                let repeated = if delayed >= 0.0 && at + channels < i {
                    echo[at] + (echo[at+channels] - echo[at]) * cursor.fract()
                } else { 0.0 };
                echo[i] = ha * (1.0-main) + 0.64 * send * vocals.0[i] * voice_a + repeated * 0.32;
                filtered_a[ch] += filter_alpha*(ha-filtered_a[ch]);
                let h_out = if mix.filter { ha+(filtered_a[ch]-ha)*main } else { ha };
                let mut wet = 0.0;
                for (n,line) in reverb.iter_mut().enumerate() {
                    let at = (positions[n]+ch)%line.len();
                    wet += line[at]*0.25;
                    line[at] = h_out*(1.0-main)*0.28+line[at]*0.82;
                }
                let sample = if time >= self.length { b[i] } else {
                    drums_a*drum_a+h_out*harmonic_a+bass_a[ch]*bass_out+vocals.0[i]*voice_a
                        +gain_b*(drums_b*drum_b+hb*harmonic_b+bass_b[ch]*bass_in+vocals.1[i]*voice_b)
                        +(repeated+wet*0.7)*wet_gain
                };
                if !sample.is_finite() { return Err("Некорректный звук сведения".into()); }
                result.push(sample);
            }
            for (n,line) in reverb.iter().enumerate() { positions[n] = (positions[n]+channels)%line.len(); }
        }
        if a.iter().any(|x| x.abs() > 0.01) && b.iter().any(|x| x.abs() > 0.01) {
            balance(&mut result, a, b, rate, channels, self.length, mix.gain);
        }
        Ok((result, mix.style))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drum_handoff_overlaps_both_decks_for_multiple_beats_without_a_gain_step() {
        let rate = 8000;
        let frames = rate as usize*12;
        let bridge = Bridge { length: 11.8, cut: 5.2, width: 4.0, period: 0.6, style: Style::BassSwap, clash: false, locked: true, tempo: None };
        let tone = |hz: f32, amp: f32| (0..frames).map(|i| amp*(std::f32::consts::TAU*hz*i as f32/rate as f32).sin()).collect::<Vec<_>>();
        let a = tone(1000.0,0.20);
        let b = tone(1400.0,0.20);
        let zero = vec![0.0;frames];
        let old = bridge.render(&a,&zero,(&zero,&zero),(&zero,&zero),rate,1).unwrap().0;
        let new = bridge.render(&zero,&b,(&zero,&zero),(&zero,&zero),rate,1).unwrap().0;
        let energy = |pcm: &[f32],from: f32,until: f32| {
            let first = (from*rate as f32) as usize;
            let last = (until*rate as f32) as usize;
            (pcm[first..last].iter().map(|x| x*x).sum::<f32>()/(last-first) as f32).sqrt()
        };
        assert!(energy(&old,4.0,4.5)>0.08 && energy(&new,4.0,4.5)>0.005);
        assert!(energy(&old,6.0,6.5)>0.02 && energy(&new,6.0,6.5)>0.05);
        for pcm in [&old,&new] {
            let gains: Vec<_> = pcm.as_chunks::<400>().0.iter().map(|w| (w.iter().map(|x| x*x).sum::<f32>()/400.0).sqrt()).collect();
            assert!(gains.windows(2).all(|p| (p[1]-p[0]).abs()<0.01));
        }
        let mixed = bridge.render(&a,&b,(&zero,&zero),(&zero,&zero),rate,1).unwrap().0;
        assert!(mixed.iter().all(|x| x.is_finite()));
        assert!(mixed[(11.9*rate as f32) as usize..].iter().zip(&b[(11.9*rate as f32) as usize..]).all(|(x,y)| (x-y).abs()<1e-7));
    }

    #[test]
    fn stem_mix_recovers_both_original_endpoints_and_moves_vocals_independently() {
        let rate = 8000;
        let frames = rate as usize*12;
        let tone = |hz: f32,amp: f32| (0..frames).map(|i| amp*(std::f32::consts::TAU*hz*i as f32/rate as f32).sin()).collect::<Vec<_>>();
        let va = tone(330.0,0.1);
        let vb = tone(550.0,0.1);
        let ha = tone(880.0,0.1);
        let hb = tone(1100.0,0.1);
        let a: Vec<_> = va.iter().zip(&ha).map(|(v,h)| v+h).collect();
        let b: Vec<_> = vb.iter().zip(&hb).map(|(v,h)| v+h).collect();
        let bridge = Bridge { length: 11.8, cut: 5.2, width: 4.0, period: 0.6, style: Style::VocalA, clash: false, locked: true, tempo: None };
        let first = bridge.render(&a,&b,(&va,&vb),(&ha,&hb),rate,1).unwrap().0;
        let second = Bridge { style: Style::VocalB, ..bridge }.render(&a,&b,(&va,&vb),(&ha,&hb),rate,1).unwrap().0;
        assert_eq!(first[0],a[0]);
        assert!(first[rate as usize*3..rate as usize*5].iter().zip(&second[rate as usize*3..rate as usize*5]).map(|(a,b)| (a-b).abs()).sum::<f32>()>100.0);
        assert_eq!(&first[frames-400..],&b[frames-400..]);
        assert_eq!(&second[frames-400..],&b[frames-400..]);
    }

    #[test]
    fn a_vocal_pause_and_a_later_drum_entry_can_share_one_transition() {
        let rate = 8000;
        let frames = 10 * rate as usize;
        let first = |i: usize| (i as f32 * 0.21).sin() * 0.25;
        let outgoing: Vec<_> = (0..frames).map(|i| if i < 25200 { first(i) } else { 0.0 }).collect();
        let entering: Vec<_> = (0..frames).map(|i| if i > 29200 { first(i) } else { 0.0 }).collect();
        let zero = vec![0.0;frames];
        let a: Vec<_> = outgoing.iter().enumerate().map(|(i,x)| x + (i as f32 * 1.8).sin()*0.06).collect();
        let b: Vec<_> = entering.iter().enumerate().map(|(i,x)| x + if i > 48000 { (i as f32 * 2.2).sin()*0.09 } else { 0.0 }).collect();
        let bridge = Bridge { length: 10.0, cut: 5.0, width: 4.0, period: 0.5, style: Style::VocalB, clash: false, locked: true, tempo: None };
        let arrangement = bridge.arrange(Deck { pcm: &a, vocals: &outgoing, harmonic: &zero },
            Deck { pcm: &b, vocals: &entering, harmonic: &zero },rate,1);
        assert!((3.1..=3.7).contains(&arrangement.voice_out), "{arrangement:?}");
        assert!(arrangement.voice_in >= arrangement.voice_out && arrangement.voice_in <= 3.8);
        assert!((arrangement.drum_center-6.0).abs()<0.05, "{arrangement:?}");
        assert_eq!(arrangement.style, Style::VocalB);
    }

    #[test]
    fn moving_grid_schedules_bass_on_the_actual_beat_and_unlocked_mix_uses_filter() {
        let mut p = Plan::basic(9,25.0,25.0);
        p.mix.swap = 0.5;
        p.beat = Some(0.6);
        p.incoming_beat = Some(0.48);
        let curve = Tempo { ratio: 1.0, end_ratio: 1.25, hold: 0.0, release: 9.0 };
        p.outgoing_tempo = Some(curve);
        let bridge = plan(&p,Style::BassSwap).unwrap();
        for n in -4..=4 {
            let delta = curve.media_time(bridge.beat_at(n)) - curve.media_time(bridge.cut);
            assert!((delta - n as f32 * 0.6).abs()<0.00001);
        }
        let samples = vec![0.12;72000];
        let zero = vec![0.0;72000];
        let loose = Bridge { locked: false, tempo: None, ..bridge };
        let (pcm,style) = loose.render(&samples,&samples,(&zero,&zero),(&samples,&samples),8000,1).unwrap();
        assert_eq!(style, Style::FilterReverb);
        assert!(pcm.iter().all(|v| v.is_finite()));
        assert!((pcm[0]-0.12).abs()<1e-6 && (pcm[71999]-0.12).abs()<0.001);
    }

    #[test]
    fn local_balance_smooths_a_hole_without_flattening_the_ends_or_stereo() {
        let a: Vec<_> = (0..64000).flat_map(|i| {
            let x = (i as f32 * 0.3).sin()*0.18;
            [x,-x]
        }).collect();
        let mut mixed = a.clone();
        for sample in &mut mixed[48000..80000] { *sample *= 0.52; }
        let before: f32 = mixed[56000..72000].iter().map(|v| v.abs()).sum();
        balance(&mut mixed,&a,&a,8000,2,7.9,1.0);
        let after: f32 = mixed[56000..72000].iter().map(|v| v.abs()).sum();
        assert!(after > before * 1.20 && after < before * 1.37);
        assert_eq!(&mixed[126400..],&a[126400..]);
        assert!(mixed.as_chunks::<2>().0.iter().all(|p| p[0] == -p[1]));
    }
}
