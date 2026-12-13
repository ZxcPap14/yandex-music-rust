use super::{models, spectral};
use crate::{audio_decoder::Decoder, stream::Buf};
use rodio::Source;
use std::{collections::VecDeque, sync::{Arc, Mutex, OnceLock, Weak}};

#[derive(Clone, Default)]
pub(super) struct Window {
    pub at: f32,
    pub energy: f32,
    pub change: f32,
    pub tags: models::Tags,
    pub section: Section,
}

pub(super) struct Map {
    pub windows: Vec<Window>,
}

type Cache = VecDeque<(Weak<Buf>, Arc<Map>)>;

pub(super) fn read(buffer: &Arc<Buf>, duration: f32, active: &impl Fn() -> bool) -> Result<Arc<Map>, String> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    {
        let mut cache = cache.lock().unwrap();
        if let Some(i) = cache.iter().position(|(key, _)| key.ptr_eq(&Arc::downgrade(buffer))) {
            let item = cache.remove(i).unwrap();
            let result = item.1.clone();
            cache.push_back(item);
            return Ok(result);
        }
    }
    if !(10.0..=720.0).contains(&duration) { return Err("Трек вне диапазона длительности расширенного режима".into()); }
    let mut decoder = Decoder::new(buffer.reader()).map_err(|error| error.to_string())?;
    let channels = usize::from(decoder.channels());
    let rate = decoder.sample_rate();
    if !(1..=2).contains(&channels) { return Err("Не поддерживается многоканальный трек".into()); }
    let step = (rate as f32 * 2.4).round() as usize * channels;
    let chunk = rate as usize * 3 * channels;
    let mut samples: Vec<_> = decoder.by_ref().take(chunk).collect();
    let mut at = 0.0;
    let mut windows = Vec::new();
    loop {
        if !models::ready() || !active() { return Err("Расширенный автомикс выключен".into()); }
        if samples.len() < channels * rate as usize / 2 { break; }
        let mut energies = [0.0; 2];
        for frame in samples.chunks_exact(channels) {
            for (ch, sample) in frame.iter().enumerate() { energies[ch] += sample * sample; }
        }
        let ch = usize::from(channels == 2 && energies[1] > energies[0]);
        let mono: Vec<_> = samples.chunks_exact(channels).map(|p| p[ch]).collect();
        let mono = spectral::resample(&mono, 1, rate, 16_000);
        let tags = models::events(&mono)?;
        let valid = ((mono.len() as f32 / 16_000.0 / 0.48).ceil() as usize).min(5);
        for (i, tags) in tags.into_iter().take(valid).enumerate() {
            let first = (i * 7680).min(mono.len());
            let last = (first + 15360).min(mono.len());
            if last == first { continue; }
            let energy = (mono[first..last].iter().map(|x| x*x).sum::<f32>() / (last-first) as f32).sqrt();
            windows.push(Window { at: at + i as f32 * 0.48, energy, change: 0.0, tags, section: Section::Unknown });
        }
        if samples.len() < chunk { break; }
        samples.drain(..step);
        samples.extend(decoder.by_ref().take(step));
        at += 2.4;
        if at > duration + 1.0 { break; }
    }
    for i in 1..windows.len().saturating_sub(1) {
        let before = &windows[i-1];
        let after = &windows[i+1];
        windows[i].change = ((after.energy - before.energy).abs() / before.energy.max(0.03)
            + (after.tags.voice - before.tags.voice).abs()
            + 0.5 * (after.tags.drums - before.tags.drums).abs()).min(3.0);
    }
    if windows.is_empty() { return Err("Не удалось построить карту трека".into()); }
    segment(&mut windows);
    let result = Arc::new(Map { windows });
    let mut cache = cache.lock().unwrap();
    cache.retain(|(key, _)| key.strong_count() > 0);
    cache.push_back((Arc::downgrade(buffer), result.clone()));
    while cache.len() > 4 { cache.pop_front(); }
    Ok(result)
}

#[derive(Clone, Copy)]
pub(super) struct Passage {
    energy: [f32; 8],
    voice: [f32; 8],
    drums: [f32; 8],
}

impl Passage {
    pub fn compare(&self, next: &Self) -> f32 {
        let mut imbalance = 0.0;
        let mut overlap = 0.0;
        let mut gaps = 0.0;
        let mut texture = 0.0;
        for i in 0..8 {
            let t = (i as f32 + 0.5) / 8.0;
            let middle = 4.0 * t * (1.0 - t);
            let a = self.energy[i];
            let b = next.energy[i];
            let power = ((1.0 - t) * a * a + t * b * b).sqrt();
            let target = self.energy[0] * (1.0 - t) + next.energy[7] * t;
            gaps += (1.0 - power / target.max(0.012)).max(0.0);
            imbalance += ((a + 0.008) / (b + 0.008)).ln().abs().min(2.0) * middle;
            overlap += (self.voice[i] * next.voice[i]).sqrt() * middle;
            texture += (self.drums[i].sqrt() - next.drums[i].sqrt()).abs() * middle;
        }
        let edge = self.energy[0].min(next.energy[7]).min(next.energy[6]);
        let landing = ((self.energy[0] + 0.008) / (next.energy[7] + 0.008)).ln().abs();
        -0.085 * imbalance - 0.15 * overlap - 0.24 * gaps - 0.07 * texture
            - 0.24 * landing - (1.0 - edge / 0.035).max(0.0)
    }
}

impl Map {
    pub fn window(&self, at: f32) -> &Window {
        let i = self.windows.partition_point(|w| w.at + 0.48 < at);
        if i > 0 && (i == self.windows.len() || at - self.windows[i-1].at - 0.48 < self.windows[i].at + 0.48 - at) {
            &self.windows[i-1]
        } else { &self.windows[i] }
    }

    pub fn passage(&self, start: f32, media: impl Fn(f32) -> f32) -> Passage {
        let mut section = Passage { energy: [0.0; 8], voice: [0.0; 8], drums: [0.0; 8] };
        for i in 0..8 {
            for j in 0..3 {
                let t = (i as f32 + (j as f32 + 0.5) / 3.0) / 8.0;
                let w = self.window(start + media(t));
                section.energy[i] += w.energy * w.energy / 3.0;
                section.voice[i] += w.tags.voice / 3.0;
                section.drums[i] += w.tags.drums / 3.0;
            }
            section.energy[i] = section.energy[i].sqrt();
        }
        section
    }

    pub fn candidates(&self, from: f32, until: f32) -> Vec<f32> {
        let peak = self.windows.iter().map(|w| w.energy).fold(0.0_f32, f32::max);
        let mut ranked: Vec<_> = self.windows.iter().filter(|w| w.at >= from && w.at <= until && w.energy > (peak * 0.15).max(0.008))
            .map(|w| (w.at, w.change + 0.25 * w.tags.drums - 0.2 * w.tags.voice)).collect();
        ranked.sort_by(|a,b| b.1.total_cmp(&a.1));
        let mut result = Vec::new();
        for (at, _) in ranked {
            if result.iter().all(|other: &f32| (at-other).abs() >= 3.8) { result.push(at); }
            if result.len() >= 12 { break; }
        }
        result
    }
}

pub(super) fn similarity(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x,y)| x*y).sum();
    let norm = (a.iter().map(|x| x*x).sum::<f32>() * b.iter().map(|x| x*x).sum::<f32>()).sqrt();
    if norm > 1e-8 { dot / norm } else { 0.0 }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) enum Section {
    #[default]
    Unknown, Intro, Outro, Verse, Refrain, Drop, Breakdown, Instrumental, Bridge,
}

fn segment(w: &mut [Window]) {
    let count = w.len();
    if count < 24 { return; }
    let peak = w.iter().map(|x| x.energy).fold(0.0_f32,f32::max);
    if peak < 0.008 { return; }
    let mut levels: Vec<_> = w.iter().map(|x| x.energy).collect();
    levels.sort_by(f32::total_cmp);
    let reference = levels[count*3/4].max(0.008);
    let contrast = |a: &Window,b: &Window| {
        let texture = if a.tags.embedding.is_empty() || b.tags.embedding.is_empty() { 0.0 }
            else { 1.0-similarity(&a.tags.embedding,&b.tags.embedding).clamp(0.0,1.0) };
        texture + 0.5*(a.energy-b.energy).abs()/reference
            + 0.45*(a.tags.voice-b.tags.voice).abs() + 0.35*(a.tags.drums.sqrt()-b.tags.drums.sqrt()).abs()
    };
    let mut novelty = vec![0.0_f32;count];
    for i in 6..count-6 {
        for j in 0..3 {
            let (a,b,c,d)=(&w[i-6+j],&w[i-3+j],&w[i+j],&w[i+3+j]);
            novelty[i] += (contrast(b,c)+contrast(a,d)-contrast(a,b)-contrast(c,d))/6.0;
        }
    }
    let mut maxima: Vec<_> = (6..count-6).filter(|&i| novelty[i]>0.12 && novelty[i]>=novelty[i-1] && novelty[i]>novelty[i+1]).collect();
    maxima.sort_by(|&i,&j| novelty[j].total_cmp(&novelty[i]));
    let mut boundaries = vec![0,count];
    for index in maxima {
        if boundaries.iter().all(|i| index.abs_diff(*i)>=10) { boundaries.push(index); }
    }
    boundaries.sort_unstable();
    for &i in boundaries.iter().skip(1).take(boundaries.len()-2) {
        for (j,window) in w.iter_mut().enumerate().take(i+3).skip(i-2) {
            window.change += novelty[i]*(1.0-0.32*j.abs_diff(i) as f32);
        }
    }
    for pair in boundaries.windows(2) {
        let (i,end)=(pair[0],pair[1]);
        let len = (end-i) as f32;
        let energy = w[i..end].iter().map(|x| x.energy).sum::<f32>()/len;
        let voice = w[i..end].iter().map(|x| x.tags.voice).sum::<f32>()/len;
        let drums = w[i..end].iter().map(|x| x.tags.drums).sum::<f32>()/len;
        let before = if i==0 { energy } else { w[i-6..i].iter().map(|x| x.energy).sum::<f32>()/6.0 };
        let repeated = boundaries.iter().any(|&j| {
            if i.abs_diff(j)<24 || j+10>count || w[i].tags.embedding.is_empty() { return false; }
            let n = (end-i).min(count-j).min(24);
            let error = (0..n).step_by(2).map(|k| contrast(&w[i+k],&w[j+k])).sum::<f32>();
            error < 0.26*n.div_ceil(2) as f32
        });
        let kind = if boundaries.len()==2 { Section::Unknown }
            else if i==0 && energy<reference && voice<0.24 { Section::Intro }
            else if end==count && energy<reference*0.88 { Section::Outro }
            else if energy>before*1.40 && energy>reference*0.90 && drums>0.015 { Section::Drop }
            else if energy<reference*0.62 && drums<0.04 { Section::Breakdown }
            else if repeated && voice>0.16 && energy>reference*0.80 { Section::Refrain }
            else if voice>0.16 { Section::Verse }
            else if i>count/3 && end<count && !repeated && energy<reference*0.92 { Section::Bridge }
            else { Section::Instrumental };
        for x in &mut w[i..end] { x.section=kind; }
    }
}

impl Map {
    pub fn phrase_fit(&self, at: f32, beat: f32, meter: usize) -> f32 {
        let span = beat*meter as f32;
        if !(0.6..=5.0).contains(&span) { return 0.0; }
        let last = self.windows.last().map_or(0.0,|x| x.at);
        let edge = |t: f32| [-0.48,0.0,0.48].into_iter().map(|dt| self.window(t+dt).change).fold(0.0_f32,f32::max);
        let mut best = 0.0_f32;
        for bars in [4.0,8.0,16.0,32.0] {
            let mut evidence = 0.0;
            let mut n = 0;
            for k in [-2.0,-1.0,1.0,2.0] {
                let t = at + k*span*bars;
                if t<span || t>last-span { continue; }
                evidence += edge(t)-0.5*(edge(t-span)+edge(t+span));
                n+=1;
            }
            if n>=2 { best=best.max(evidence/n as f32); }
        }
        best.min(edge(at)).clamp(0.0,1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_candidates_keep_late_entries_and_early_exits_but_avoid_silence() {
        let map = Map { windows: (0..400).map(|i| Window {
            at: i as f32 * 0.48, energy: if i > 380 { 0.00001 } else { 0.15 },
            change: if i % 32 == 0 { 2.0 } else { 0.0 }, ..Default::default()
        }).collect() };
        let exits = map.candidates(130.0, 189.0);
        assert!(exits.iter().any(|at| *at < 160.0));
        assert!(exits.iter().all(|at| *at < 183.0));
        assert!(map.candidates(0.0, 70.0).iter().any(|at| *at > 30.0));
        assert_eq!(map.window(1000.0).at, map.windows.last().unwrap().at);
        assert!((similarity(&[0.0,1.0], &[0.0,2.0])-1.0).abs() < 1e-6);
    }

    #[test]
    fn passage_penalizes_a_hole_and_two_leads_away_from_the_midpoint() {
        let baseline = Passage { energy: [0.2;8], voice: [0.0;8], drums: [0.2;8] };
        let lead = Passage { voice: [0.8;8], ..baseline };
        let mut clash = baseline;
        clash.voice[1] = 0.9;
        clash.voice[2] = 0.9;
        let mut hole = baseline;
        hole.energy[5..7].fill(0.001);
        assert!(lead.compare(&clash) < lead.compare(&baseline)-0.1);
        assert!(lead.compare(&hole) < lead.compare(&baseline)-0.4);
    }

    #[test]
    fn recurrent_sung_sections_and_quiet_breaks_are_distinct() {
        let mut w: Vec<_> = (0..160).map(|i| {
            let sung = i/32==1 || i/32==3;
            let mut x = Window { at:i as f32*0.48,energy:if sung { 0.18 } else { 0.06 },..Default::default() };
            x.tags.voice=if sung {0.72} else {0.02};
            x.tags.embedding=if sung {vec![0.1,1.0]} else {vec![1.0,0.1]};
            x
        }).collect();
        segment(&mut w);
        assert_eq!(w[12].section,Section::Intro);
        assert_eq!(w[50].section,Section::Refrain);
        assert_eq!(w[85].section,Section::Breakdown);
        assert_eq!(w[115].section,Section::Refrain);
        assert_eq!(w[150].section,Section::Outro);
        let map=Map { windows:w };
        assert!(map.phrase_fit(32.0*0.48,0.48,4)>map.phrase_fit(40.0*0.48,0.48,4));
    }
}
