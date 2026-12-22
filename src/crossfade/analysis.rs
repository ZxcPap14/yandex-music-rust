use super::{harmony::Harmony, tempo::Tempo, Mix, Plan};

pub(crate) const EDGE_SECONDS: f32 = 32.0;

#[derive(Clone, Copy, Default)]
struct Level {
    rms: f32,
    bass: f32,
    kick: f32,
    mid: f32,
    high: f32,
}

pub(crate) struct Edge {
    bins: Vec<Level>,
    hop: f32,
    start: f32,
    eof: bool,
    harmony: Harmony,
    rhythm: super::rhythm::Rhythm,
}

#[derive(Clone, Copy)]
struct Pulse {
    period: f32,
    phase: f32,
}

impl Edge {
    pub(crate) fn read(mut pcm: impl Iterator<Item = f32>, rate: u32, channels: u16, start: f32) -> Option<Self> {
        if !(8_000..=192_000).contains(&rate) || !(1..=8).contains(&channels) { return None; }
        let frames = (rate + 50) / 100;
        let hop = frames as f32 / rate as f32;
        let window = if start == 0.0 { 32.0 } else { EDGE_SECONDS + 2.0 };
        let limit = (window / hop).ceil() as usize;
        let alpha = 1.0 - (-std::f32::consts::TAU * 160.0 / rate as f32).exp();
        let mut low = [0.0; 8];
        let kick_alpha = 1.0 - (-std::f32::consts::TAU * 80.0 / rate as f32).exp();
        let mut kick_low = [0.0; 8];
        let upper_alpha = 1.0 - (-std::f32::consts::TAU * 2600.0 / rate as f32).exp();
        let mut upper = [0.0; 8];
        let stride = (rate / 5000).max(1);
        let mut pair = [0.0; 2];
        let mut subframes = 0;
        let mut tonal = Vec::with_capacity(limit * frames as usize / stride as usize);
        let mut bins = Vec::with_capacity(limit);
        let mut eof = false;
        'audio: for _ in 0..limit {
            let (mut sum, mut bass, mut kick, mut mid, mut high) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for _ in 0..frames {
                for ch in 0..usize::from(channels) {
                    let Some(x) = pcm.next() else { eof = true; break 'audio };
                    low[ch] += alpha * (x - low[ch]);
                    kick_low[ch] += kick_alpha * (x - kick_low[ch]);
                    kick += kick_low[ch] * kick_low[ch];
                    upper[ch] += upper_alpha * (x - upper[ch]);
                    mid += (upper[ch] - low[ch]).powi(2);
                    high += (x - upper[ch]).powi(2);
                    if ch < 2 { pair[ch] += x; }
                    sum += x * x;
                    bass += low[ch] * low[ch];
                }
                subframes += 1;
                if subframes == stride {
                    tonal.push([pair[0] / stride as f32, pair[1] / stride as f32]);
                    pair = [0.0; 2];
                    subframes = 0;
                }
            }
            let count = (frames * u32::from(channels)) as f32;
            bins.push(Level { rms: (sum / count).sqrt(), bass: (bass / count).sqrt(), kick: (kick / count).sqrt(), mid: (mid / count).sqrt(), high: (high / count).sqrt() });
        }
        if bins.len() < 12 { return None; }
        let harmony = Harmony::read(&tonal, rate as f32 / stride as f32);
        Some(Self { bins, hop, start, eof, harmony, rhythm: super::rhythm::Rhythm::read(&tonal, rate as f32 / stride as f32) })
    }

    fn audible(&self) -> Option<(usize, usize)> {
        let peak = self.bins.iter().map(|v| v.rms).fold(0.0_f32, f32::max);
        if peak < 0.0004 { return None; }
        let gate = (peak * 0.008).clamp(0.00007, 0.001);
        let first = self.bins.iter().position(|v| v.rms > gate)?;
        let last = self.bins.iter().rposition(|v| v.rms > gate)?;
        Some((first, last + 1))
    }

    fn pulse(&self, first: usize, end: usize) -> Option<Pulse> {
        self.counted_pulse(first, end).or_else(|| self.pattern_pulse(first, end)).or_else(|| {
            self.rhythm.pulse(first as f32 * self.hop, end as f32 * self.hop)
                .map(|(period, phase)| Pulse { period, phase: self.start + phase })
        })
    }

    fn pattern_pulse(&self, first: usize, end: usize) -> Option<Pulse> {
        let section = &self.bins[first..end];
        if section.len() < 450 { return None; }
        let mut last = section[0];
        let mut novelty = Vec::with_capacity(section.len());
        let mut moments = [(0.0_f32, 0.0_f32); 3];
        let mut strongest = 0.0_f32;
        for &frame in section {
            let increase = [(frame.kick-last.kick).max(0.0) * 2.0 + (frame.bass-last.bass).max(0.0) * 0.25, (frame.mid-last.mid).max(0.0), (frame.high-last.high).max(0.0)];
            let attack = increase.map(|x| (40.0 * x).ln_1p());
            for (i,&v) in attack.iter().enumerate() {
                moments[i].0 += v;
                moments[i].1 += v*v;
                strongest = strongest.max(increase[i]);
            }
            novelty.push(attack);
            last = frame;
        }
        if strongest < 0.006 { return None; }
        for m in &mut moments {
            m.0 /= novelty.len() as f32;
            m.1 = (m.1 / novelty.len() as f32 - m.0*m.0).max(0.0).sqrt().max(0.045);
        }
        for frame in &mut novelty {
            for (v, &(mean, dev)) in frame.iter_mut().zip(&moments) { *v = ((*v-mean) / dev).clamp(-2.0,5.0); }
        }
        let mut corr = [0.0_f32; 405];
        for (lag, score) in corr.iter_mut().enumerate().skip(15) {
            let (mut dot,mut left,mut right) = (0.0,0.0,0.0);
            for (x,y) in novelty[lag..].iter().zip(&novelty) {
                for ch in 0..3 {
                    dot += x[ch]*y[ch];
                    left += x[ch]*x[ch];
                    right += y[ch]*y[ch];
                }
            }
            *score = dot / (left * right).sqrt().max(0.001);
        }
        let at = |t: f32| {
            let i = t as usize;
            corr[i] + (corr[i+1] - corr[i])*t.fract()
        };
        let mut best = 0.0;
        let mut lag = 0.0;
        for step in 264..=800 {
            let l = step as f32 / 8.0;
            let (a,b,c) = (at(l),at(2.0*l),at(4.0*l));
            let votes = [a,b,c].iter().filter(|&&s| s > 0.13).count();
            if votes < 2 { continue; }
            let score = 0.32*a + 0.38*b + 0.30*c + 0.045*at(l*0.5)
                - 0.025*(l/52.0).log2().abs();
            if score > best { best = score; lag = l; }
        }
        if best < 0.19 { return None; }
        let mut phases = [0.0_f32; 32];
        for (i,v) in novelty.iter().enumerate() {
            let slot = ((i as f32 / lag).fract() * 32.0).round() as usize % 32;
            phases[slot] += v[0].max(0.0) + 0.8*v[1].max(0.0) + 0.35*v[2].max(0.0);
        }
        let strength = |i| phases[i] + 0.7*(phases[(i+1)%32] + phases[(i+31)%32]);
        let phase = (0..32).max_by(|&a,&b| strength(a).total_cmp(&strength(b)))?;
        if strength(phase) < phases.iter().sum::<f32>() * 0.10 { return None; }
        Some(Pulse { period: lag*self.hop, phase: self.start + (first as f32 + phase as f32 * lag / 32.0) * self.hop })
    }

    fn counted_pulse(&self, first: usize, end: usize) -> Option<Pulse> {
        let levels = &self.bins[first..end];
        if levels.len() < 250 { return None; }
        let mut previous = Level::default();
        let mut onsets = Vec::with_capacity(levels.len());
        for &v in levels {
            let rise = (v.rms - previous.rms).max(0.0) + 2.0 * (v.kick - previous.kick).max(0.0) + 0.5 * (v.bass - previous.bass).max(0.0)
                + 0.65 * (v.high - previous.high).max(0.0);
            onsets.push(rise);
            previous = v;
        }
        let max = onsets.iter().copied().fold(0.0_f32, f32::max);
        if max < 0.004 { return None; }
        let mut peaks: Vec<(usize, f32)> = Vec::new();
        for (i, &v) in onsets.iter().enumerate().filter(|(_, v)| **v > max * 0.12) {
            if let Some(last) = peaks.last_mut().filter(|p| i - p.0 < 7) {
                if v > last.1 { *last = (i, v); }
            } else { peaks.push((i, v)); }
        }
        if peaks.len() < 5 { return None; }
        let mut best = 0.0;
        let mut grid = None;
        let weight: f32 = peaks.iter().map(|p| p.1).sum();
        for lag in 33..=85 {
            let mut real = 0.0;
            let mut imag = 0.0;
            for &(i, w) in &peaks {
                let angle = std::f32::consts::TAU * (i % lag) as f32 / lag as f32;
                let (sin, cos) = angle.sin_cos();
                real += w * cos;
                imag += w * sin;
            }
            let phase = imag.atan2(real) * lag as f32 / std::f32::consts::TAU;
            let mut aligned = 0;
            for &(i, _) in &peaks {
                let beat = (i as f32 - phase) / lag as f32;
                if (beat - beat.round()).abs() <= 0.12 { aligned += 1; }
            }
            let coverage = (aligned as f32 * lag as f32 / levels.len() as f32).min(1.0);
            let score = real.hypot(imag) / weight * coverage;
            if score > best {
                best = score;
                grid = Some((lag as f32, phase));
            }
        }
        if best < 0.52 {
            grid = subdivision_grid(&peaks, levels.len());
        }
        let (lag, phase) = grid?;
        let (mut sw, mut sx, mut sy, mut sxx, mut sxy) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, w) in peaks {
            let y = i as f32;
            let x = ((y - phase) / lag).round();
            if (y - phase - x * lag).abs() > 0.15 * lag { continue; }
            sw += w;
            sx += w * x;
            sy += w * y;
            sxx += w * x * x;
            sxy += w * x * y;
        }
        let variance = sw * sxx - sx * sx;
        if variance <= 0.0 { return None; }
        let slope = (sw * sxy - sx * sy) / variance;
        Some(Pulse { period: slope * self.hop, phase: self.start + (first as f32 + (sy - slope * sx) / sw) * self.hop })
    }

    fn bass_entry(&self, end: f32) -> Option<f32> {
        let opening = self.level(0.0, 2.0);
        let mut best = 0.08;
        let mut entry = None;
        let mut t = 2.0;
        while t < (end - 1.8).min(20.0) {
            let before = self.level(t - 1.0, t);
            let hit = self.level(t, t + 0.40);
            let after = self.level(t + 0.40, t + 1.6);
            let rise = hit.bass.min(after.bass) - before.bass;
            let score = rise + 0.25 * (after.rms - before.rms);
            if score > best && rise > before.bass * 0.60 && opening.bass < after.bass * 0.45
                && opening.rms < after.rms * 0.65 {
                best = score;
                entry = Some(t);
            }
            t += 0.025;
        }
        entry
    }

    fn entry_pulse(&self, first: usize, end: usize, at: f32) -> Option<Pulse> {
        let from = ((at / self.hop) as usize).clamp(first, end);
        let local = || self.pulse(from, (from + (13.0 / self.hop) as usize).min(end));
        let global = || self.pulse(first, end);
        let pulse = if from == first { global().or_else(local) } else { local().or_else(global) };
        pulse.or_else(|| self.pulse(first.max(end.saturating_sub((12.0 / self.hop) as usize)), end))
    }

    #[cfg(test)]
    pub(crate) fn measured_bpm(&self) -> Option<f32> {
        let (a, b) = self.audible()?;
        self.pulse(a,b).map(|p| 60.0 / p.period)
    }

    #[cfg(test)]
    pub(crate) fn levels(&self) -> Vec<(f32, f32, f32, f32)> {
        (0..(self.bins.len() as f32 * self.hop).ceil() as usize).map(|i| {
            let t = self.start + i as f32;
            let v = self.level(t, t+1.0);
            (v.rms, v.bass, v.mid, v.high)
        }).collect()
    }

    fn bar(&self, pulse: Pulse) -> Option<f32> {
        let mut strengths = [0.0; 4];
        let mut counts = [0u32; 4];
        let first = ((self.start - pulse.phase) / pulse.period).ceil() as i32;
        let end = self.start + self.hop * self.bins.len() as f32;
        for beat in first..=((end - pulse.phase - 0.07) / pulse.period).floor() as i32 {
            let time = pulse.phase + beat as f32 * pulse.period;
            let hit = self.level(time, time + 0.07);
            let before = self.level(time - 0.07, time);
            let slot = beat.rem_euclid(4) as usize;
            strengths[slot] += (hit.bass - before.bass).max(0.0) + 0.3 * (hit.rms - before.rms).max(0.0);
            counts[slot] += 1;
        }
        if counts.iter().any(|&n| n < 2) { return None; }
        for (s,n) in strengths.iter_mut().zip(counts) { *s /= n as f32; }
        let mut order = [0,1,2,3];
        order.sort_by(|&a,&b| strengths[b].total_cmp(&strengths[a]));
        (strengths[order[0]] > strengths[order[1]] * 1.23 + 0.005)
            .then_some(pulse.phase + order[0] as f32 * pulse.period)
    }

    fn phrase_exit(&self, pulse: Pulse, end: f32, overlap: f32) -> f32 {
        let bar = self.bar(pulse);
        let grid = if bar.is_some() { pulse.period * 4.0 } else { pulse.period };
        let origin = bar.unwrap_or(pulse.phase);
        let latest = (origin + ((end - origin + 0.035) / grid).floor() * grid).min(end);
        let earliest = (end - (overlap * 0.65).min(6.0).min(end * 0.12)).max(self.start + pulse.period * 2.0);
        let mut chosen = latest;
        let mut score = 0.25;
        let mut at = latest;
        while at >= earliest {
            if at + pulse.period * 2.0 > self.start + self.bins.len() as f32 * self.hop {
                at -= grid;
                continue;
            }
            let before = self.level(at - pulse.period * 2.0, at);
            let after = self.level(at, at + pulse.period * 2.0);
            let change = (before.mid - after.mid) / before.mid.max(0.025)
                + 0.35 * (before.rms - after.rms) / before.rms.max(0.025)
                - 0.16 * (end - at) / grid;
            if change > score { chosen = at; score = change; }
            at -= grid;
        }
        if chosen > self.start { chosen } else { end }
    }

    fn level(&self, from: f32, to: f32) -> Level {
        let bin = |s: f32| (((s - self.start) / self.hop).round() as usize).min(self.bins.len());
        let slice = &self.bins[bin(from)..bin(to)];
        let count = slice.len().max(1) as f32;
        let power = |band: fn(&Level) -> f32| (slice.iter().map(|v| band(v).powi(2)).sum::<f32>() / count).sqrt();
        Level { rms: power(|v| v.rms), bass: power(|v| v.bass), kick: power(|v| v.kick), mid: power(|v| v.mid), high: power(|v| v.high) }
    }
}

#[derive(Clone, Copy)]
struct Grid {
    pulse: Pulse,
    meter: usize,
    downbeat: Option<f32>,
    confidence: f32,
    drift: f32,
    phrase: Option<(usize,f32)>,
}

impl Edge {
    fn grid(&self, seed: Pulse, from: f32, until: f32) -> Grid {
        let start = ((from - seed.phase) / seed.period).ceil() as i32;
        let last = ((until - seed.phase) / seed.period).floor() as i32;
        let mut points = Vec::new();
        let mut accents = Vec::new();
        for n in start..=last {
            let at = seed.phase + n as f32 * seed.period;
            let radius = (seed.period * 0.18 / self.hop).round().min(12.0) as i32;
            let mut best = (0.0,at);
            for k in -radius..=radius {
                let t = at + k as f32*self.hop;
                let i = ((t-self.start)/self.hop).round() as usize;
                if i < 2 || i+2 >= self.bins.len() { continue; }
                let x = self.bins[i-2];
                let y = self.bins[i+1];
                let attack = 1.5*(y.kick-x.kick).max(0.0) + 0.5*(y.rms-x.rms).max(0.0)
                    + (y.high-x.high).max(0.0);
                let score = attack / (1.0 + 0.012 * (k*k) as f32);
                if score > best.0 { best = (score,t); }
            }
            let hit = self.level(at, at+seed.period*0.4);
            let before = self.level(at-seed.period*0.4, at);
            let accent = best.0 + (hit.bass-before.bass).max(0.0) + 0.32*hit.kick;
            accents.push((accent,hit));
            if best.0 > 0.009 { points.push(((n-start) as f32, best.1-at, best.0.sqrt().min(0.65))); }
        }
        let mut grid = Grid { pulse: seed, meter: 4, downbeat: None, confidence: 0.0, drift: 0.0, phrase: None };
        if points.len()<5 { return grid; }
        let (mut sx,mut sy,mut sw) = (0.0,0.0,0.0);
        for &(x,y,w) in &points { sx+=x*w; sy+=y*w; sw+=w; }
        let (mx,my) = (sx/sw,sy/sw);
        let mut xx = 0.0;
        let mut xy = 0.0;
        for &(x,y,w) in &points { xx+=(x-mx).powi(2)*w; xy+=(x-mx)*(y-my)*w; }
        let delta = (xy/xx.max(0.01)).clamp(-0.006,0.006);
        let error = points.iter().map(|&(x,y,w)| w*(y-my-delta*(x-mx)).abs()).sum::<f32>()/sw;
        let coverage = points.len() as f32 / accents.len() as f32;
        let confidence = (coverage*1.35).min(1.0) * (1.0-error/0.060).clamp(0.0,1.0);
        let phase = seed.phase + start as f32 * seed.period;
        let correction = if confidence > 0.52 { delta } else { 0.0 };
        grid.pulse = Pulse { period: seed.period+correction, phase: phase+(my-correction*mx).clamp(-0.045,0.045)*confidence };
        grid.confidence = confidence;
        let residual = |low:f32, high:f32| {
            let mut sum = 0.0;
            let mut weight = 0.0;
            for &(x,y,w) in &points {
                let t = x / accents.len() as f32;
                if t>=low && t<high { sum+=w*(y-my-correction*(x-mx)); weight+=w; }
            }
            sum / weight.max(0.001)
        };
        grid.drift = (residual(0.0,0.25)+residual(0.75,1.0)-2.0*residual(0.35,0.65)).abs();
        let mut strongest = 0.16;
        let mut offset = 0;
        for meter in [4,3] {
            if accents.len() < meter*3 { continue; }
            let mut scores = [0.0;4];
            for (slot,score) in scores.iter_mut().enumerate().take(meter) {
                let mut count = 0;
                for hit in accents.iter().skip(slot).step_by(meter) { *score+=hit.0; count+=1; }
                *score/=count as f32;
            }
            let mean = scores.iter().sum::<f32>() / meter as f32;
            for (slot,&score) in scores.iter().enumerate().take(meter) {
                let contrast = (score-mean)/mean.max(0.015) - if meter==3 { 0.12 } else { 0.0 };
                if contrast>strongest {
                    strongest=contrast;
                    grid.meter=meter;
                    offset=slot;
                    grid.downbeat=Some(grid.pulse.phase+slot as f32*grid.pulse.period);
                }
            }
        }
        if grid.downbeat.is_some() {
            let mut changes = Vec::new();
            for index in (offset..accents.len()).step_by(grid.meter) {
                if index < grid.meter || index+grid.meter>accents.len() { continue; }
                let features = |slice: &[(f32,Level)]| {
                    let mut sum = [0.0;4];
                    for &(strength,hit) in slice {
                        for (dst,v) in sum.iter_mut().zip([strength,hit.bass,hit.mid,hit.high]) { *dst+=v; }
                    }
                    sum
                };
                let a = features(&accents[index-grid.meter..index]);
                let b = features(&accents[index..index+grid.meter]);
                let novelty = a.iter().zip(b).map(|(x,y)| (x-y).abs()/(x+y+0.03)).sum::<f32>();
                changes.push(((index-offset)/grid.meter,novelty));
            }
            let mut score = 0.35;
            for bars in [4,8,16,32] {
                for slot in 0..bars {
                    let hits: Vec<_> = changes.iter().filter(|(index,_)| index%bars==slot).collect();
                    if hits.len()<2 { continue; }
                    let value = hits.iter().map(|x| x.1).sum::<f32>()/hits.len() as f32;
                    if value>score {
                        score=value;
                        grid.phrase=Some((bars,grid.pulse.phase+(offset+slot*grid.meter) as f32*grid.pulse.period));
                    }
                }
            }
        }
        grid
    }
}

fn subdivision_grid(peaks: &[(usize, f32)], span: usize) -> Option<(f32, f32)> {
    let mut top = 0.0;
    let mut result = None;
    let total = peaks.iter().map(|&(_, w)| w.sqrt()).sum::<f32>();
    for eighths in 260..=740 {
        let period = eighths as f32 * 0.125;
        let mut histogram = [0.0; 24];
        for &(i, w) in peaks {
            let bin = ((i as f32 / period).fract() * 24.0).round() as usize % 24;
            histogram[bin] += w.sqrt();
        }
        let neighborhood = |i: usize| histogram[i] + histogram[(i+23)%24] * 0.8 + histogram[(i+1)%24] * 0.8;
        let (phase, primary, secondary) = (0..24).map(|i| (i,neighborhood(i),neighborhood((i+12)%24)))
            .max_by(|a,b| (a.1 + 0.55*a.2).total_cmp(&(b.1 + 0.55*b.2)))?;
        let score = (primary + 0.55 * secondary) / total;
        if score <= top || primary < total * 0.24 { continue; }
        let phase = phase as f32 * period / 24.0;
        let mut last = i32::MIN;
        let mut hits = 0;
        let mut halves = [0; 2];
        for &(i, _) in peaks {
            let beat = (i as f32 - phase) / period;
            let index = beat.round() as i32;
            if (beat - index as f32).abs() < 0.085 && index != last {
                last = index;
                hits += 1;
                halves[usize::from(i >= span / 2)] += 1;
            }
        }
        let expected = span as f32 / period;
        if hits < 5 || hits as f32 / expected < 0.40 || halves.iter().any(|&n| n < 2) { continue; }
        top = score;
        result = Some((period, phase));
    }
    if top >= 0.39 { result } else { None }
}

pub(crate) fn plan(out: &Edge, incoming: &Edge, duration: f32, next_duration: f32, seconds: u8) -> Option<Plan> {
    plan_pair(out,incoming,duration,next_duration,seconds,false)
}

#[derive(Clone, Copy, Default)]
struct Attack {
    low: f32,
    high: f32,
}

impl Attack {
    fn dot(self, other: Self) -> f32 {
        self.low * other.low + self.high * other.high
    }
}

impl Edge {
    fn attacks(&self, from: f32, step: f32, n: usize) -> Vec<Attack> {
        let level = |time: f32| {
            let at = ((time - self.start) / self.hop).round() as usize;
            self.bins[at.min(self.bins.len() - 1)]
        };
        (0..n).map(|i| {
            let t = from + step * i as f32;
            let a = level(t - 0.025);
            let b = level(t);
            Attack {
                low: ((b.kick - a.kick) * 1.5 + (b.bass - a.bass) * 0.5).clamp(0.0, 0.22),
                high: ((b.high - a.high) * 2.0 + (b.mid - a.mid) * 0.4).clamp(0.0, 0.17),
            }
        }).collect()
    }
}

fn correlation(a: &[Attack], b: &[Attack]) -> f32 {
    let (mut aa, mut ab, mut bb) = (0.0, 0.0, 0.0);
    for (&x, &y) in a.iter().zip(b) {
        aa += x.dot(x);
        ab += x.dot(y);
        bb += y.dot(y);
    }
    ab / (aa * bb).sqrt().max(0.0001)
}

pub(super) fn refine(out: &Edge, incoming: &Edge, plan: &mut Plan) -> f32 {
    let length = plan.end - plan.start;
    if plan.tempo_mismatch || plan.beat.is_none() || plan.incoming_beat.is_none() {
        let period = plan.beat.or(plan.incoming_beat).unwrap_or(0.5);
        let mut clashes=0;
        for i in 0..4 {
            let span=length*0.25;
            let at=plan.start-out.start+span*i as f32;
            let cue=plan.cue+span*i as f32;
            if out.harmony.clashes(at,at+span,&incoming.harmony,cue,cue+span)==Some(true) { clashes+=1; }
        }
        plan.key_clash |= clashes>=2;
        return out.harmony.compatibility(plan.start-out.start,&incoming.harmony,plan.cue,length,1.0,period)-0.12*clashes as f32;
    }
    let period=plan.beat.unwrap();
    let ratio = plan.tempo.map_or(1.0, |tempo| tempo.ratio);
    let n = (length * 100.0) as usize;
    if n < 180 { return 0.0; }
    let a = out.attacks(plan.start, 0.01, n);
    let b = incoming.attacks(plan.cue, 0.01 * ratio, n);
    let agreement = |offset: i32| {
        let left = offset.max(0) as usize;
        let right = (-offset).max(0) as usize;
        let span = n - left - right;
        let parts: [f32; 3] = std::array::from_fn(|i| {
            let l = i * span / 3;
            let r = (i + 1) * span / 3;
            correlation(&a[left+l..left+r], &b[right+l..right+r])
        });
        0.25 * (parts[0] + parts[2]) + 0.5 * parts[1] + 0.25 * parts[0].min(parts[2])
    };
    let mut best = agreement(0);
    let mut offset = 0;
    for lag in -5_i32..=5 {
        let score = agreement(lag) - 0.012 * lag.abs() as f32;
        if score > best + 0.025 {
            best = score;
            offset = lag;
        }
    }
    if best > 0.32 {
        let cut = plan.lead_in + (length - plan.lead_in) * plan.mix.swap;
        let shift = 0.01 * offset.max(0) as f32;
        plan.start += shift;
        plan.cue += 0.01 * (-offset).max(0) as f32 * ratio;
        plan.lead_in = (plan.lead_in - shift).max(0.0);
        plan.mix.swap = ((cut - shift - plan.lead_in) / (length - shift - plan.lead_in).max(0.1)).clamp(0.15, 0.85);
    }
    let mut clashes = 0;
    for i in 0..4 {
        let t = length * i as f32 * 0.25;
        let start = plan.start - out.start + t;
        let cue = plan.cue + ratio * t;
        if out.harmony.clashes(start, start + length * 0.25, &incoming.harmony, cue, cue + ratio * length * 0.25) == Some(true) {
            clashes += 1;
        }
    }
    plan.key_clash |= clashes >= 2;
    let lag = (period * 100.0).round() as usize;
    let stability = |v: &[Attack]| {
        [lag, lag * 2, lag * 4].into_iter().filter(|&k| k < n / 2)
            .map(|k| correlation(&v[k..], &v[..n-k])).fold(0.0_f32, f32::max)
    };
    let stable = stability(&a).min(stability(&b));
    if stable < 0.20 && best < 0.24 {
        plan.tempo = None;
        plan.tempo_mismatch = true;
    }
    let harmonic = out.harmony.compatibility(plan.start-out.start, &incoming.harmony, plan.cue, length, ratio, period);
    let density = |events: &[Attack]| events.windows(3).filter(|s| {
        let v = s[1].dot(s[1]);
        v>0.001 && v>s[0].dot(s[0]) && v>=s[2].dot(s[2])
    }).count() as f32 / length;
    let texture = ((density(&a)+1.0)/(density(&b)+1.0)).ln().abs();
    harmonic - 0.14*texture - 0.12 * clashes as f32 + (best - 0.24) * 1.5 + (stable - 0.32) * 0.9
}

pub(super) fn plan_advanced(out: &Edge, incoming: &Edge, duration: f32, next_duration: f32, seconds: u8) -> Option<Plan> {
    plan_pair(out,incoming,duration,next_duration,seconds,true)
}

fn plan_pair(out: &Edge, incoming: &Edge, duration: f32, next_duration: f32, seconds: u8, advanced: bool) -> Option<Plan> {
    let (out_first, out_last) = out.audible()?;
    let (in_first, in_last) = incoming.audible()?;
    if !out.eof { return None; }
    let audible_end = out.start + out_last as f32 * out.hop;
    let file_end = out.start + out.bins.len() as f32 * out.hop;
    if (file_end - duration).abs() > 2.0 { return None; }
    let mut end = if file_end - audible_end > 0.35 {
        (audible_end + 0.12).max(file_end - 2.0)
    } else { file_end };
    let intro = in_first as f32 * incoming.hop;
    let next_duration = if incoming.eof { incoming.bins.len() as f32 * incoming.hop } else { next_duration };
    let limit = f32::from(seconds).min(end * 0.5).min(next_duration * 0.5);
    if limit < 0.1 { return None; }
    let mut length = limit;
    let mut alignment = None;
    let mut lock = None;
    let mut echo_ms = 0;
    let outgoing = out.pulse(out_first, out_last);
    let drop = incoming.bass_entry(in_last as f32 * incoming.hop);
    let next = incoming.entry_pulse(in_first, in_last, drop.unwrap_or(intro));
    let local_span = (limit + 4.0).clamp(10.0, EDGE_SECONDS);
    let ga = outgoing.filter(|_| advanced).map(|p| out.grid(p, (end-local_span).max(out.start), end));
    let entry = drop.unwrap_or(intro);
    let gb = next.filter(|_| advanced).map(|p| incoming.grid(p, entry, (entry+local_span).min(in_last as f32 * incoming.hop)));
    let outgoing = ga.map(|g| g.pulse).or(outgoing);
    let next = gb.map(|g| g.pulse).or(next);
    let unstable = ga.zip(gb).is_some_and(|(x,y)| {
        (x.downbeat.is_some() && y.downbeat.is_some() && x.meter!=y.meter)
            || x.drift.max(y.drift)>0.080 || x.confidence.min(y.confidence)<0.12
    });
    let ratio = outgoing.zip(next).filter(|_| !unstable).map(|(a,b)| {
        let r = b.period / a.period;
        if r > 1.5 { r * 0.5 } else if r < 0.7 { r * 2.0 } else { r }
    });
    let range = if advanced { 0.70..=1.50 } else { 0.86..=1.15 };
    let tempo_mismatch = unstable || ratio.is_some_and(|r| !range.contains(&r));
    if tempo_mismatch && !advanced {
        length = length.min((limit * 0.45).clamp(0.75, 2.0));
    }
    let mut cue = 0.0;
    // Сдвиг входа на «дроп» следующего трека — только для расширенного автомикса: в обычном
    // «Плавном переходе» следующий трек всегда начинается с 0:00 (иначе пропускалось
    // начало на 10–15 с у треков с тихим вступлением).
    if advanced {
        if let Some(hit) = drop.filter(|&at| at > length * 0.70 && length >= 1.0 && (outgoing.is_some() || next.is_some())) {
            let max_cue = (next_duration * 0.12).min(15.0);
            let desired = (hit - length * 0.57).clamp(0.0, max_cue);
            cue = if let Some(pulse) = next {
                let beat = pulse.phase + ((desired - pulse.phase) / pulse.period).round() * pulse.period;
                beat.clamp(0.0, (hit - 0.55).min(max_cue).max(0.0))
            } else { desired };
        }
    }
    let intro = (intro - cue).max(0.0);
    if let (Some(a), Some(b), Some(ratio)) = (outgoing, next, ratio) {
        if range.contains(&ratio) {
            let speed = if (ratio - 1.0).abs() > 0.002 { ratio } else { 1.0 };
            alignment = Some((a.phase - (b.phase - cue) / speed, a.period));
            if let Some((x,y)) = ga.zip(gb).filter(|_| (b.period/a.period-speed).abs()<0.01) {
                if let Some((left,right)) = x.downbeat.zip(y.downbeat) {
                    let bar = a.period*x.meter as f32;
                    alignment = Some((left - (right-cue)/speed,bar));
                    if let Some(((m,l),(n,r))) = x.phrase.zip(y.phrase) {
                        let shift = l-(r-cue)/speed;
                        let size = bar*m.min(n) as f32;
                        let first = shift + ((end-length-shift)/size).ceil()*size;
                        if first < end-length*0.78 { alignment=Some((shift,size)); }
                    }
                }
            } else if (a.period - b.period).abs() < a.period * 0.16 {
                if let (Some(left), Some(right)) = (out.bar(a), incoming.bar(b)) {
                    alignment = Some((left - (right - cue) / speed, 4.0 * a.period));
                }
            }
            if speed != 1.0 { lock = Some(speed); }
        } else {
            alignment = Some((a.phase - (b.phase - cue), a.period));
            echo_ms = (500.0 * a.period).round() as u16;
        }
    }
    let loud = |v: Level| v.rms > 0.14;
    if !advanced && drop.is_none() && alignment.is_none() && loud(out.level(end - length, end)) && loud(incoming.level(cue + intro, cue + intro + length)) {
        length = length.min((limit * 0.65).max(1.0));
    }
    length = length.max(intro + 0.5).min(limit);
    let mut start = end - length;
    if let Some((phase, beat)) = alignment {
        let aligned = phase + ((start - phase) / beat).ceil() * beat;
        if end - aligned >= (intro + 0.5).max(length * 0.5) { start = aligned; }
    }
    if let (Some(a), Some((phase, aligned_step)), Some(ratio)) = (outgoing, alignment, ratio) {
        let meter = ga.map_or(4.0,|g| g.meter as f32);
        if range.contains(&ratio) && limit >= a.period * meter {
            let boundary = if file_end - end > 0.35 || meter != 4.0 { end } else { out.phrase_exit(a, end, limit) };
            let bar = aligned_step.max(a.period*meter);
            let aligned = phase + ((boundary - limit - phase) / bar).ceil() * bar;
            if boundary - aligned >= (limit * 0.50).max(intro + a.period * 2.0) {
                end = boundary;
                start = aligned;
                length = end - start;
            }
        }
    }
    let mut cut_beat = None;
    if echo_ms > 0 {
        if let (Some(a), Some(b)) = (outgoing, next) {
            let target = intro + 0.29 * (end - start - intro).max(0.0);
            let entering = b.phase - cue + ((target + cue - b.phase) / b.period).round() * b.period;
            let leaving = a.phase + ((start + entering - a.phase) / a.period).round() * a.period;
            let proposed = leaving - entering;
            if proposed >= end - length && entering > intro + 0.06 && entering < (end - proposed) * 0.75 {
                start = proposed;
                cut_beat = Some(entering);
            }
        }
    }
    if let (Some(hit), Some(pulse)) = (drop, outgoing) {
        let elapsed = (hit - cue) / lock.unwrap_or(1.0);
        if elapsed > 0.15 && elapsed < length * 0.86 {
            let anchor = pulse.phase + ((end - length + elapsed - pulse.phase) / pulse.period).ceil() * pulse.period;
            let proposed = anchor - elapsed;
            if end - proposed >= elapsed + 0.16 {
                start = proposed;
                cut_beat = Some(elapsed);
            }
        }
    }
    let length = end - start;
    let left = out.level(start, end);
    let right = incoming.level(cue + intro, cue + (length * lock.unwrap_or(1.0)).max(intro));
    let has_bass = |v: Level| v.bass > 0.015 && v.bass > v.rms * 0.18;
    let bass = has_bass(left) && has_bass(right);
    let clash = out.harmony.clashes(start - out.start, end - out.start, &incoming.harmony, cue + intro, cue + length * lock.unwrap_or(1.0));
    let mids = left.mid.min(right.mid) > 0.045;
    let lead_in = (intro / lock.unwrap_or(1.0) - 0.08).clamp(0.0, 2.0).min((length - 0.1).max(0.0));
    let active = (length - lead_in).max(0.1);
    if echo_ms == 0 && next.is_none() && clash == Some(true) {
        if let Some(beat) = outgoing { echo_ms = (500.0 * beat.period).round() as u16; }
    }
    let pivot = if echo_ms > 0 { 0.29 } else { 0.5 };
    let mut swap = pivot;
    let mut width = 0.25;
    if let Some(beat) = outgoing {
        let bar = ga.map_or_else(|| out.bar(beat), |g| g.downbeat);
        let origin = start + lead_in;
        let first = ((origin + active * 0.18 - beat.phase) / beat.period).ceil() as i32;
        let last = ((origin + active * 0.82 - beat.phase) / beat.period).floor() as i32;
        let mut high_score = f32::NEG_INFINITY;
        for n in first..=last {
            let hit = beat.phase + n as f32 * beat.period;
            let at = (hit - origin) / active;
            let entry = cue + (hit - start) * lock.unwrap_or(1.0);
            let window = beat.period * 0.45;
            let before = out.level(hit - window, hit).mid;
            let after = out.level(hit, hit + window).mid;
            let opens = incoming.level(entry, entry + window).mid - incoming.level(entry - window, entry).mid;
            let mut score = -1.8 * (at - pivot).abs()
                + 0.32 * ((before - after) / left.mid.max(0.025)).clamp(-1.0, 1.0)
                + 0.24 * (opens / right.mid.max(0.025)).clamp(-1.0, 1.0);
            if let Some(bar) = bar {
                let phase = (hit - bar) / (ga.map_or(4.0,|g|g.meter as f32) * beat.period);
                if (phase - phase.round()).abs() < 0.04 { score += 0.30; }
            }
            if score > high_score { swap = at; high_score = score; }
        }
        if let Some(hit) = cut_beat { swap = ((hit - lead_in) / active).clamp(0.15,0.85); }
        width = (beat.period * 0.55 / active).clamp(0.035, 0.32);
    }
    let tempo = if let Some(ratio) = lock {
        let period = outgoing.unwrap().period;
        let release = if advanced {
            let available = (next_duration-cue-length*ratio-0.12)/(0.5*(1.0+ratio));
            let release = (period*16.0).clamp(6.0,12.0).min(available);
            if release < 1.2 { return None; }
            release
        } else { (period*4.0).clamp(1.2,3.0) };
        Some(Tempo { ratio, end_ratio: 1.0, hold: length, release })
    } else { None };
    Some(Plan { start, end, lead_in, cue, beat: outgoing.map(|p| p.period), incoming_beat: next.map(|p| p.period), meter: ga.map_or(4, |g| g.meter), tempo_mismatch, key_clash: clash == Some(true), tempo, outgoing_tempo: None,
        mix: Mix { bass, dense: loud(left) && loud(right), bands: outgoing.is_some() && next.is_some() || mids && (clash == Some(true) || bass || left.high.min(right.high) > 0.018),
            tight_mid: echo_ms > 0 || mids && clash.unwrap_or(left.mid > left.rms * 0.68 && right.mid > right.rms * 0.68),
            hats: left.high.max(right.high) > 0.012, swap, width, echo_ms, trim: [0; 8] } })

}

pub(super) fn continuity(out: &Edge, incoming: &Edge, plan: &Plan) -> f32 {
    let length=plan.end-plan.start;
    if length<1.6 { return 0.0; }
    let frames=(length*10.0).floor() as usize;
    let left=|t:f32| plan.start+plan.outgoing_tempo.map_or(t,|curve|curve.media_time(t));
    let right=|t:f32| plan.cue+plan.tempo.map_or(t,|curve|curve.media_time(t));
    let center=plan.lead_in+(length-plan.lead_in)*plan.mix.swap;
    let power = |t:f32| {
        let a=out.level(left(t),left((t+0.1).min(length)));
        let b=incoming.level(right(t),right(t+0.1));
        let phase=((t+0.05)/length).clamp(0.0,1.0);
        let x=((t+0.05-center)/(length*0.40)+0.5).clamp(0.0,1.0);
        let band=|v:Level| v.mid*v.mid+v.high*v.high+0.28*v.rms*v.rms;
        let low=|v:Level| v.bass*v.bass;
        let mix=|u:f32| u*u*(3.0-2.0*u);
        (1.0-mix(phase))*band(a)+mix(phase)*band(b)+0.50*((1.0-mix(x))*low(a)+mix(x)*low(b))
    };
    let envelope:Vec<_>=(0..frames).map(|i|power(i as f32*0.1)).collect();
    let levels:Vec<_>=envelope.windows(5).map(|w|10.0*(w.iter().sum::<f32>()*0.2+0.00015).log10()).collect();
    let mut ranked=levels.clone();
    ranked.sort_by(f32::total_cmp);
    let median=ranked[ranked.len()/2];
    let worst=levels.windows(6).map(|s|(s[5]-s[0]).abs()).fold(0.0_f32,f32::max);
    let gap=(median-ranked[ranked.len()/12]-3.0).max(0.0);
    let landing=(median-levels[levels.len()-1]).abs().max((median-levels[0]).abs());
    let jump=(worst-3.0).max(0.0);
    (0.13*jump+0.12*gap+0.09*(landing-2.0).max(0.0)).min(2.4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording(rate: u32, seconds: f32, f: impl Fn(f32) -> f32) -> Edge {
        let samples = (0..(rate as f32 * seconds) as usize).flat_map(|i| {
            let x = f(i as f32 / rate as f32);
            [x, -x]
        });
        Edge::read(samples, rate, 2, 0.0).unwrap()
    }

    fn drums(rate: u32, bpm: f32, offset: f32) -> Edge {
        recording(rate, 14.0, |t| {
            if t < offset { return 0.0; }
            let beat = (t - offset) % (60.0 / bpm);
            0.8 * (-beat * 18.0).exp() * (beat * 65.0 * std::f32::consts::TAU).sin()
        })
    }

    #[test]
    fn matches_the_beat_phase_across_rates_and_stereo_polarity() {
        let out = drums(44_100, 127.0, 0.17);
        let incoming = drums(48_000, 126.0, 0.08);
        let mix = plan(&out, &incoming, 14.0, 14.0, 6).unwrap();
        let beats = (mix.start + 0.08 - 0.17) / (60.0 / 127.0);
        assert!((beats - beats.round()).abs() < 0.06, "start {}", mix.start);
        let first = (mix.start + 0.08 / mix.tempo.unwrap().ratio - 0.17) / (60.0 / 127.0);
        assert!((first / 4.0 - (first / 4.0).round()).abs() < 0.03);
        assert!(mix.end - mix.start >= 8.0 * 60.0 / 127.0 - 0.05);
        assert!(mix.end - mix.start <= 6.01);
        assert!(mix.mix.bass);
    }

    #[test]
    fn clashing_melodies_use_a_narrower_midrange_swap_than_a_fifth() {
        let note = |hz: f32| recording(44_100, 12.0, |t| {
            0.22 * (std::f32::consts::TAU * hz * t).sin()
                + 0.27 * (-t.rem_euclid(0.5) * 28.0).exp() * (std::f32::consts::TAU * 64.0 * t).sin()
        });
        let a = note(261.63);
        let fifth = note(392.0);
        let semitone = note(277.18);
        assert_eq!(a.harmony.clashes(6.0, 12.0, &semitone.harmony, 0.0, 6.0), Some(true));
        assert_eq!(a.harmony.clashes(6.0, 12.0, &fifth.harmony, 0.0, 6.0), Some(false));
        let clash = plan(&a,&semitone,12.0,12.0,6).unwrap();
        let compatible = plan(&a,&fifth,12.0,12.0,6).unwrap();
        assert!(clash.mix.bands && clash.mix.tight_mid);
        assert!(!compatible.mix.tight_mid);
    }

    #[test]
    fn accents_align_across_four_beat_bars() {
        let bars = |accent: usize| recording(48_000, 15.0, |t| {
            let beat = (t * 2.0).floor() as usize;
            let amp = if beat % 4 == accent { 0.9 } else { 0.28 };
            let phase = t % 0.5;
            amp * (-phase * 18.0).exp() * (phase * 64.0 * std::f32::consts::TAU).sin()
        });
        let a = bars(0);
        let b = bars(1);
        let mix = plan(&a, &b, 15.0, 15.0, 6).unwrap();
        let bars = (mix.start + 0.5) / 2.0;
        assert!((bars - bars.round()).abs() < 0.026, "start {}", mix.start);
        assert!(mix.mix.bands && mix.mix.bass);
    }

    #[test]
    fn the_first_sustained_bass_entry_lands_on_an_outgoing_beat() {
        let out = drums(44_100, 120.0, 0.12);
        let incoming = recording(44_100, 32.0, |t| {
            let base = 0.035 * (t * std::f32::consts::TAU * 330.0).sin();
            if t < 9.0 { return base; }
            let beat = (t - 9.0).rem_euclid(0.5);
            base + 0.55 * (t * std::f32::consts::TAU * 64.0).sin() * (0.75 + 0.25 * (-beat * 15.0).exp())
        });
        let mix = plan_advanced(&out, &incoming,14.0,120.0,6).unwrap();
        let cue = mix.cue;
        let at = mix.start + (9.0 - cue);
        let beats = (at - 0.12) * 2.0;
        assert!(cue > 1.0 && cue < 9.0);
        assert!((beats - beats.round()).abs() < 0.10, "cue {cue} at {at}");
        assert!((mix.start + (mix.end - mix.start) * mix.mix.swap - at).abs() < 0.10);
        // Обычный «Плавный переход» не сдвигает вход следующего трека: он всегда с 0:00.
        let basic = plan(&out, &incoming, 14.0, 120.0, 6).unwrap();
        assert_eq!(basic.cue, 0.0);
    }

    #[test]
    fn mixes_115_and_128_bpm_for_multiple_bars_instead_of_a_two_second_fade() {
        for (left, right) in [(115.0, 128.0), (128.0, 115.0), (90.0, 100.0), (140.0, 125.0)] {
            let out = drums(44_100, left, 0.17);
            let incoming = drums(48_000, right, 0.08);
            let mix = plan(&out, &incoming, 14.0, 14.0, 9).unwrap();
            let tempo = mix.tempo.unwrap();
            assert!((tempo.ratio - left / right).abs() < 0.008, "{left}/{right}: {tempo:?}");
            assert!(mix.end - mix.start >= 3.5, "{left}/{right}: {} seconds", mix.end - mix.start);
            assert!(mix.mix.bands && mix.mix.bass && mix.mix.echo_ms == 0);
            for beat in 1..8 {
                let incoming_hit = 0.08 + beat as f32 * 60.0 / right;
                let output_hit = mix.start + (incoming_hit - mix.cue) / tempo.ratio;
                let phase = (output_hit - 0.17) * left / 60.0;
                assert!((phase - phase.round()).abs() < 0.075, "{left}/{right}: beat {beat} phase {phase}");
            }
        }
    }

    #[test]
    fn exits_on_a_section_boundary_before_a_quiet_outro() {
        let rate = 44_100;
        let start = 8.0;
        let samples = ((start * rate as f32) as usize..rate as usize * 40).flat_map(|i| {
            let t = i as f32 / rate as f32;
            let beat = t.rem_euclid(0.5);
            let accent = if ((t * 2.0) as usize).is_multiple_of(4) { 0.65 } else { 0.3 };
            let drum = accent * (-beat * 25.0).exp() * (std::f32::consts::TAU * 64.0 * beat).sin();
            let melody = if t < 36.0 { 0.3 } else { 0.02 } * (std::f32::consts::TAU * 440.0 * t).sin();
            [drum + melody, drum - melody]
        });
        let out = Edge::read(samples, rate, 2, start).unwrap();
        let incoming = drums(48_000, 120.0, 0.08);
        let mix = plan(&out, &incoming, 40.0, 120.0, 9).unwrap();
        assert!((35.8..36.2).contains(&mix.end), "exit {}", mix.end);
        assert!(mix.end - mix.start > 5.5);
        assert!(mix.tempo.is_none());
        assert!(mix.mix.bands && mix.mix.bass);
    }

    #[test]
    fn advanced_mode_keeps_different_tempos_aligned_through_the_whole_mix() {
        for (left,right) in [(102.0,125.0),(125.0,102.0),(90.0,125.0),(125.0,90.0),(80.0,110.0),(160.0,110.0)] {
            let out = drums(44_100,left,0.17);
            let incoming = drums(48_000,right,0.08);
            let mix = plan_advanced(&out,&incoming,14.0,120.0,9).unwrap();
            let tempo = mix.tempo.unwrap();
            let raw = left/right;
            let expected = if raw > 1.5 { raw*0.5 } else if raw < 0.7 { raw*2.0 } else { raw };
            assert!((tempo.ratio-expected).abs()<0.012,"{left}/{right}: {tempo:?}");
            assert!(mix.end-mix.start>=3.5,"{left}/{right}: {} seconds",mix.end-mix.start);
            assert!(!mix.tempo_mismatch && mix.mix.echo_ms==0);
            for beat in 1..8 {
                let incoming_hit = 0.08+beat as f32*60.0/right;
                let output_hit = mix.start+(incoming_hit-mix.cue)/tempo.ratio;
                let phase = (output_hit-0.17)*left/60.0;
                assert!((phase-phase.round()).abs()<0.09,"{left}/{right}: beat {beat} phase {phase}");
            }
        }
    }

    #[test]
    fn incompatible_tempos_get_a_shorter_overlap() {
        let out = drums(44_100, 120.0, 0.1);
        let incoming = drums(48_000, 94.0, 0.35);
        let mix = plan(&out, &incoming, 14.0, 14.0, 9).unwrap();
        assert!(mix.end - mix.start <= 2.01);
        assert!((230..270).contains(&mix.mix.echo_ms));
    }

    #[test]
    fn silence_noise_and_dense_music_use_different_transitions() {
        let tone = |t: f32| 0.6 * (t * 100.0 * std::f32::consts::TAU).sin();
        let out = recording(48_000, 14.0, |t| if t < 13.0 { tone(t) } else { 0.0 });
        let incoming = recording(44_100, 14.0, |t| if t > 0.8 { tone(t) } else { 0.0 });
        let mix = plan(&out, &incoming, 14.0, 14.0, 6).unwrap();
        assert!((13.1..13.15).contains(&mix.end));
        assert!((0.70..=0.74).contains(&mix.lead_in));
        assert!(mix.mix.dense && mix.mix.bass);
        assert!(mix.end - mix.start < 4.0);
        let quiet = recording(44_100, 14.0, |t| 0.03 * tone(t));
        let gentle = plan(&quiet, &quiet, 14.0, 14.0, 6).unwrap();
        assert!(!gentle.mix.dense && !gentle.mix.bass);
        assert!((gentle.end - gentle.start - 6.0).abs() < 0.01);
        let silent = recording(44_100, 4.0, |_| 0.0);
        assert!(plan(&silent, &incoming, 4.0, 14.0, 6).is_none());
    }

    #[test]
    fn measured_attacks_repair_phase_in_both_directions() {
        for (x,y) in [(0.23,0.19),(0.14,0.17)] {
            let a = drums(44_100,120.0,x);
            let b = drums(48_000,120.0,y);
            let mut plan = Plan::basic(10,24.0,24.0);
            plan.start = 0.0;
            plan.end = 10.0;
            plan.beat = Some(0.5);
            plan.incoming_beat = Some(0.5);
            plan.mix.swap = 0.5;
            let fit = refine(&a,&b,&mut plan);
            assert!(fit > 0.5 && !plan.tempo_mismatch);
            assert!(((x-plan.start)-(y-plan.cue)).abs()<0.011);
            assert!((plan.start + plan.mix.swap * (plan.end-plan.start)-5.0).abs()<0.001);
        }
    }

    #[test]
    fn a_grid_without_attacks_does_not_force_time_stretching() {
        let a = recording(44_100,12.0, |_| 0.1);
        let mut plan = Plan::basic(8,16.0,16.0);
        plan.beat = Some(0.5);
        plan.incoming_beat = Some(0.4);
        plan.tempo = Some(Tempo { ratio: 0.8, end_ratio: 1.0, hold: 0.0, release: 8.0 });
        refine(&a,&a,&mut plan);
        assert!(plan.tempo.is_none() && plan.tempo_mismatch);
    }

    #[test]
    fn forecast_penalizes_a_sudden_ending_and_respects_the_actual_cue() {
        let edge=|hole|recording(16000,15.0,|t| {
            let gain=if hole && (7.2..8.2).contains(&t) {0.005} else {0.25};
            gain*(t*std::f32::consts::TAU*330.0).sin()
        });
        let (a,b)=(edge(false),edge(true));
        let mut plan=Plan::basic(8,16.0,18.0);
        plan.mix.swap=0.5;
        let score=continuity(&a,&b,&plan);
        plan.cue=5.0;
        assert!(score>continuity(&a,&b,&plan)+0.5);
    }

    #[test]
    fn corrects_local_grid_error_and_recognizes_triple_and_common_time() {
        for meter in [3_usize,4] {
            let track=recording(16000,16.0,|t| {
                let t=t-0.18;
                if t<0.0 { return 0.0; }
                let beat=t%0.501;
                let gain=if ((t/0.501) as usize).is_multiple_of(meter) { 0.95 } else { 0.3 };
                gain*(-beat*22.0).exp()*(beat*65.0*std::f32::consts::TAU).sin()
            });
            let g=track.grid(Pulse { period:0.500,phase:0.18 },0.0,15.95);
            assert!(g.confidence>0.7 && g.drift<0.02);
            assert_eq!(g.meter,meter);
            assert!((g.pulse.period-0.501).abs()<0.00055,"{}",g.pulse.period);
            assert!((g.downbeat.unwrap()-0.18).abs()<0.035);
        }
    }
}
