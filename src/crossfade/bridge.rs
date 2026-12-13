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
    let raw:Vec<_>=result.chunks(step).map(|p| p.iter().map(|x| x*x).sum::<f32>()/p.len() as f32).collect();
    for i in 0..output.len() {
        let t = (i as f32 * hop / length).min(1.0);
        let weight = smooth(0.10, 0.90, t);
        let b_gain = incoming + (1.0 - incoming) * smooth(0.40, 1.0, t);
        let target = power(&left, i, 9) * (1.0 - weight) + power(&right, i, 9) * b_gain * b_gain * weight;
        let actual = power(&output, i, 5);
        let correction = ((target + 0.0004) / (actual + 0.0004)).powf(0.36).clamp(0.78, 1.36);
        let mut rescue=1.0_f32;
        if i>=24 && i+24<=raw.len() && t>0.15 && t<0.85 {
            let avg=|s:&[f32]| s.iter().sum::<f32>()/s.len() as f32;
            let middle=avg(&raw[i-4..i+4]);
            let outer=avg(&raw[i-24..i-12]).min(avg(&raw[i+12..i+24]));
            if outer>0.005 && middle>0.001 {
                rescue=(outer*0.68/middle).powf(0.34).clamp(1.0,1.34);
            }
        }
        gains.push((correction*rescue).min(1.36));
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
        let mut mix = self.arrange(
            Deck { pcm: a, vocals: vocals.0, harmonic: beds.0 },
            Deck { pcm: b, vocals: vocals.1, harmonic: beds.1 },
            rate, channels,
        );
        if let (Some(left), Some(right)) = (super::meter::measure(a,rate,channels),super::meter::measure(b,rate,channels)) {
            let reserve = (left.spread.max(right.spread)*0.12).clamp(0.0,1.5);
            let cap = 4.0 - reserve;
            let gain = (left.integrated - right.integrated).clamp(-cap,cap);
            mix.gain = 10.0_f32.powf(gain / 20.0);
        }
        #[cfg(test)]
        println!("arrangement {mix:?}");
        let alpha = |hz: f32| 1.0-(-std::f32::consts::TAU*hz/rate as f32).exp();
        let bass_alpha = alpha(160.0);
        let presence = alpha(3300.0);
        let memory = alpha(4.0);
        let mut mask = Mask::default();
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
            let (bass_out,bass_in) = mask.gains(bass_out,bass_in);
            let mut covariance = [0.0;3];
            let mut upper = [0.0;2];
            let mut voices = [0.0;2];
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
                covariance[0] += bass_a[ch]*bass_a[ch];
                covariance[1] += bass_b[ch]*bass_b[ch];
                covariance[2] += bass_a[ch]*bass_b[ch];
                voices[0] += (vocals.0[i]*voice_a).powi(2);
                voices[1] += (vocals.1[i]*voice_b).powi(2);
                let mut ha = beds.0[i]-harmonic_bass_a[ch];
                let mut hb = beds.1[i]-harmonic_bass_b[ch];
                let drums_a = x-bass_a[ch]-ha;
                let drums_b = y-bass_b[ch]-hb;
                let mut shade = |deck: usize, h: f32, opposite: f32| {
                    let mid = &mut mask.split[deck][ch];
                    *mid += presence*(h-*mid);
                    let air = h-*mid;
                    upper[deck] += air*air;
                    let voice = mask.voice[1-deck];
                    let busy = mask.air[1-deck];
                    h - *mid*(0.24*voice/(voice+0.0016))*opposite
                        - air*(0.18*busy/(busy+0.00025))*opposite
                };
                ha = shade(0,ha,harmonic_b);
                hb = shade(1,hb,harmonic_a);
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
            let update = |s: &mut f32,v: f32| *s+=memory*(v/channels as f32-*s);
            for (x,y) in mask.low.iter_mut().zip(covariance) { update(x,y); }
            for (x,y) in mask.voice.iter_mut().zip(voices) { update(x,y); }
            for (x,y) in mask.air.iter_mut().zip(upper) { update(x,y); }
            for (n,line) in reverb.iter().enumerate() { positions[n] = (positions[n]+channels)%line.len(); }
        }
        if a.iter().any(|x| x.abs() > 0.01) && b.iter().any(|x| x.abs() > 0.01) {
            balance(&mut result, a, b, rate, channels, self.length, mix.gain);
        }
        Ok((result, mix.style))
    }
}

impl Bridge {
    fn percussion_fill(self, source: Deck<'_>, mix: &mut [f32], rate: u32, channels: usize) -> bool {
        if !self.locked || self.length < self.period*8.0 { return false; }
        let pulse = if self.period>0.80 { self.period*0.5 } else { self.period };
        let bounds = |k:i32| {
            let offset = k as f32*pulse;
            let at=self.tempo.map_or(self.cut+offset,|curve|curve.output_time(curve.media_time(self.cut)+offset));
            (at*rate as f32).round() as usize
        };
        let energy = |pcm:&[f32]| pcm.iter().map(|x| x*x).sum::<f32>()/pcm.len().max(1) as f32;
        let mut best = 0.0;
        let mut selected = None;
        let local = |start:usize,end:usize| energy(&mix[start*channels..end*channels]);
        for k in -6..=6 {
            let (start,end) = (bounds(k),bounds(k+2));
            if start < (rate as f32*self.length*0.22) as usize || end > (rate as f32*self.length*0.88) as usize || end<=start { continue; }
            let deficit = local(start,end);
            let width=(end-start)/2;
            let before=local(start.saturating_sub(width),start);
            let after=local(end,(end+width).min(mix.len()/channels));
            if deficit > 0.62*before.min(after) { continue; }
            for offset in [2,4,6] {
                let (from,to)=(bounds(k-offset),bounds(k-offset+2));
                if from==0 || to<=from || (to-from).abs_diff(end-start)>(end-start)/12 { continue; }
                let span = from*channels..to*channels;
                let total = energy(&source.pcm[span.clone()]);
                if total < 0.0025 || deficit > total*0.45 || energy(&source.vocals[span.clone()])>0.045*total { continue; }
                let strength = span.clone().map(|i| (source.pcm[i]-source.vocals[i]-source.harmonic[i]).powi(2)).sum::<f32>()/span.len() as f32;
                if strength<0.24*total { continue; }
                let score = strength*(1.0-deficit/total);
                if score>best {
                    best=score;
                    let level = ((0.60*total-deficit)/strength).sqrt().min(0.66);
                    selected=Some((k,offset,level));
                }
            }
        }
        let Some((k,offset,level))=selected else { return false };
        let (start,end)=(bounds(k),bounds(k+2));
        for frame in start..end {
            let t=frame as f32/rate as f32;
            let lag=pulse*offset as f32;
            let src=self.tempo.map_or(t-lag,|curve|curve.output_time(curve.media_time(t)-lag))*rate as f32;
            let j=src as usize;
            if j+1>=start { continue; }
            let envelope = smooth(0.0,0.008,t-start as f32/rate as f32)*smooth(0.0,0.080,end as f32/rate as f32-t);
            let drum = |i:usize| source.pcm[i]-source.vocals[i]-source.harmonic[i];
            for ch in 0..channels {
                let i=j*channels+ch;
                let value=drum(i)+(drum(i+channels)-drum(i))*src.fract();
                mix[frame*channels+ch] += level*envelope*value;
            }
        }
        true
    }
}

fn penalty(pcm: &[f32], rate: u32, channels: usize, left: &super::meter::Loudness, right: &super::meter::Loudness) -> f32 {
    let Some(measured) = super::meter::measure(pcm,rate,channels) else { return 1000.0 };
    let n = measured.blocks.len();
    let mut total = 0.0;
    let mut worst = 0.0_f32;
    let mut previous = 0.0;
    for (i,&level) in measured.blocks.iter().enumerate() {
        let t = (i as f32+0.5)/n as f32;
        let middle = 4.0*t*(1.0-t);
        let target = left.integrated*(1.0-t)+right.integrated*t;
        let local = left.blocks[i]*(1.0-t)+right.blocks[i]*t;
        let error = level - (target+0.42*(local-target).clamp(-5.0,5.0));
        let gap = (-error-2.0).max(0.0);
        let jump = if i==0 { 0.0 } else { ((level-previous).abs()-1.6).max(0.0) };
        let loss = middle*(0.12*error.abs()+0.22*gap*gap+0.16*(error-2.0).max(0.0).powi(2)+jump*jump);
        worst = worst.max(loss);
        total += loss;
        previous = level;
    }
    let peak_cost = pcm.chunks((rate as usize/40)*channels).map(|p| {
        let peak = p.iter().map(|x| x.abs()).fold(0.0_f32,f32::max);
        (peak-0.974).max(0.0).powi(2)
    }).sum::<f32>();
    let band:Vec<_>=pcm.chunks_exact((rate as usize/10)*channels).map(|p| {
        p.iter().map(|x| x*x).sum::<f32>()/p.len() as f32
    }).collect();
    let mut dip=0.0_f32;
    for bins in [5,10,15] {
        for span in band.windows(12+bins) {
            let reference=span[..6].iter().sum::<f32>().min(span[6+bins..].iter().sum::<f32>())/6.0;
            let inside=span[6..6+bins].iter().sum::<f32>()/bins as f32;
            let loss=10.0*((reference+0.0004)/(inside+0.0004)).log10();
            dip=dip.max((loss-2.5).max(0.0));
        }
    }
    let shock=band.windows(10).map(|p| {
        let a=p[..5].iter().sum::<f32>();
        let b=p[5..].iter().sum::<f32>();
        (10.0*((a+0.001)/(b+0.001)).log10().abs()-3.0).max(0.0)
    }).fold(0.0_f32,f32::max);
    (total+peak_cost*1.6)/n as f32 + 0.055*worst + 0.015*dip*dip + 0.016*shock*shock
}

impl Bridge {
    pub fn select(self, left: Deck<'_>, right: Deck<'_>, rate: u32, channels: usize, active: &impl Fn() -> bool) -> Result<(Vec<f32>,Style),String> {
        let a = left.pcm;
        let b = right.pcm;
        let levels = super::meter::measure(a,rate,channels).zip(super::meter::measure(b,rate,channels));
        let mut best = None;
        let mut cost = f32::INFINITY;
        let range = |step| self.beat_at(step).clamp(self.length*0.29,self.length*0.71);
        let options = [
            self,
            Self { cut:range(-2), style:if self.clash { Style::FilterReverb } else { Style::VocalB }, width:self.width*0.78, ..self },
            Self { cut:range(2), style:if self.clash { Style::FilterReverb } else { Style::VocalA }, width:self.width*1.18, ..self },
            Self { cut:range(0), style:Style::FilterReverb, width:self.width*0.68, ..self },
        ];
        for (i,option) in options.into_iter().enumerate() {
            if !active() { return Err("Подготовка сведения отменена".into()); }
            let (pcm,style) = option.render(a,b,(left.vocals,right.vocals),(left.harmonic,right.harmonic),rate,channels)?;
            let Some((l,r)) = &levels else { return Ok((pcm,style)) };
            let score = penalty(&pcm,rate,channels,l,r) + if i==0 { 0.0 } else { 0.012 };
            #[cfg(test)]
            println!("variant {i} {style:?} penalty {score:.3}");
            if score < cost { best = Some((pcm,style)); cost = score; }
        }
        let (mut output,style) = best.ok_or_else(|| "Нет корректного варианта сведения".to_string())?;
        if let Some((l,r)) = &levels {
            let mut looped = output.clone();
            if self.percussion_fill(left,&mut looped,rate,channels)
                && penalty(&looped,rate,channels,l,r)+0.025 < penalty(&output,rate,channels,l,r) {
                #[cfg(test)]
                println!("selected two-beat percussion fill");
                output=looped;
            }
        }
        Ok((output,style))
    }
}

#[derive(Default)]
struct Mask {
    low: [f32;3],
    voice: [f32;2],
    air: [f32;2],
    split: [[f32;2];2],
}

impl Mask {
    fn gains(&self, out: f32, incoming: f32) -> (f32,f32) {
        let [a,b,cross] = self.low;
        let corr = (cross / (a*b+1e-9).sqrt()).clamp(-1.0,1.0);
        let same = 1.0/(1.0+2.0*out*incoming*corr.max(0.0)).sqrt();
        let oppose = smooth(0.30,0.90,-corr);
        let favor = smooth(-0.25,0.25,incoming-out);
        let (y,x) = (favor*std::f32::consts::FRAC_PI_2).sin_cos();
        (same*(out+(x-out)*oppose),same*(incoming+(y-incoming)*oppose))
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

    #[test]
    fn loop_repairs_a_gap_only_with_clean_locked_percussion() {
        let drum:Vec<_>=(0..64000).map(|i| 0.4*(i as f32*0.3).sin()).collect();
        let zero=vec![0.0;drum.len()];
        let bridge=Bridge { length:8.0,cut:4.0,width:3.0,period:0.5,style:Style::BassSwap,clash:false,locked:true,tempo:None };
        let deck = |singing:bool| Deck { pcm:&drum,vocals:if singing {&drum} else {&zero},harmonic:&zero };
        let mut pcm=drum.clone();
        assert!(!bridge.percussion_fill(deck(false),&mut pcm,8000,1));
        pcm[32000..40000].fill(0.0);
        assert!(!bridge.percussion_fill(deck(true),&mut pcm,8000,1));
        assert!(!(Bridge { locked:false,..bridge }).percussion_fill(deck(false),&mut pcm,8000,1));
        assert!(bridge.percussion_fill(deck(false),&mut pcm,8000,1));
        assert!(pcm[32000..40000].iter().map(|x| x*x).sum::<f32>()>100.0);
        assert_eq!(&pcm[..32000],&drum[..32000]);
        assert_eq!(&pcm[40000..],&drum[40000..]);
    }

    #[test]
    fn correlated_bass_preserves_gain_and_opposing_bass_has_a_shorter_null() {
        let linked = Mask { low:[0.1,0.1,0.1], ..Default::default() };
        let anti = Mask { low:[0.1,0.1,-0.1], ..Default::default() };
        let (a,b) = linked.gains(0.8,0.6);
        assert!((a+b-1.0).abs()<0.001);
        let (a,b)=anti.gains(0.8,0.6);
        assert!(a-b>0.85);
        assert_eq!(anti.gains(1.0,0.0),(1.0,0.0));
    }

    #[test]
    fn ranking_rejects_a_gap_or_an_overload_in_the_middle() {
        let audio:Vec<_>=(0..48000).map(|i| 0.32*(i as f32*0.3).sin()).collect();
        let stats=super::super::meter::measure(&audio,8000,1).unwrap();
        let score=|data:&[f32]| penalty(data,8000,1,&stats,&stats);
        for gain in [0.10,4.0] {
            let mut changed=audio.clone();
            for x in &mut changed[16000..32000] { *x*=gain; }
            assert!(score(&changed)>score(&audio)+1.0);
        }
    }
}
