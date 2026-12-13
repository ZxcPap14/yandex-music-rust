use super::{analysis::{self, Edge, EDGE_SECONDS}, song_map::{self, Map}, spectral, bridge::{self, Bridge}, Plan};
use crate::{audio_decoder::Decoder, stream::Buf};
use rodio::Source;
use std::{collections::HashMap, sync::Arc, time::Duration};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Style { BassSwap, FilterReverb, BeatFade, VocalA, VocalB }

impl Style {
    pub fn title(self) -> &'static str {
        match self {
            Self::BassSwap => "Обмен басом",
            Self::FilterReverb => "Фильтр и реверберация",
            Self::BeatFade => "Уход в такт",
            Self::VocalA => "Голос текущего трека на бите следующего",
            Self::VocalB => "Голос следующего трека на текущем бите",
        }
    }
}

pub(crate) struct Prepared {
    pub plan: Plan,
    pub intro: Decoder,
    pub style: Style,
}

struct Candidate {
    end: f32,
    cue: f32,
    style: Style,
    score: f32,
}

fn choose(a: &Map, b: &Map, duration: f32, next_duration: f32, position: f32, seconds: u8) -> Vec<Candidate> {
    let earliest = (duration * 0.65).max(duration-90.0).max(position + f32::from(seconds) + 1.0);
    let mut exits = a.candidates(earliest, duration-0.8);
    exits.extend(a.candidates(earliest.max(duration-24.0), duration-0.8));
    exits.sort_by(f32::total_cmp);
    exits.dedup();
    if exits.is_empty() && duration-position > f32::from(seconds)+1.0 { exits.push(duration-0.5); }
    let mut entries = b.candidates(0.0, (next_duration * 0.45).min(90.0));
    entries.extend(b.candidates(0.0, (next_duration * 0.20).min(25.0)));
    entries.sort_by(f32::total_cmp);
    entries.dedup();
    if !entries.iter().any(|at| *at < 1.0) { entries.push(0.0); }
    let mut candidates = Vec::new();
    for end in exits {
        let span = f32::from(seconds);
        let outgoing = a.passage(end-span, |t| span*t);
        let left = a.window(end-span*0.5);
        for &cue in &entries {
            if cue+f32::from(seconds)*1.3 > next_duration { continue; }
            let right = b.window(cue+f32::from(seconds)*0.5);
            if left.energy < 0.008 || right.energy < 0.008 { continue; }
            let tempo_section = a.window(end);
            let compatibility = song_map::similarity(&left.tags.genre, &right.tags.genre)
                + 0.4 * song_map::similarity(&left.tags.moods, &right.tags.moods);
            use song_map::Section;
            let continuity = match (left.section,right.section) {
                (Section::Refrain,Section::Refrain|Section::Verse) => -0.45,
                (Section::Breakdown|Section::Outro,Section::Breakdown|Section::Intro) => -0.36,
                (Section::Instrumental|Section::Outro,Section::Verse|Section::Drop) => 0.20,
                (Section::Breakdown|Section::Bridge,Section::Drop) => 0.32,
                (_,Section::Intro) => 0.10,
                _ => 0.0,
            };
            let timbre = song_map::similarity(&left.tags.embedding,&right.tags.embedding);
            let energy = (left.energy / right.energy).ln().abs();
            let fit = outgoing.compare(&b.passage(cue, |t| span*t));
            let score = compatibility * 0.55 + 0.22 * tempo_section.change + 0.18 * b.window(cue).change
                + 0.65 * fit + continuity + 0.30 * timbre
                - 0.12 * energy
                - 0.030 * (duration-end-14.0).max(0.0) - 0.65 * (duration-end)/duration - 1.3 * cue/next_duration - 0.026 * (cue - 12.0).max(0.0);
            let style = if left.tags.voice > 0.25 && right.tags.drums > 0.005 && right.tags.voice < left.tags.voice * 0.85 {
                Style::VocalA
            } else if right.tags.voice > 0.25 && left.tags.drums > 0.005 && left.tags.voice < right.tags.voice * 0.85 {
                Style::VocalB
            } else if compatibility < 0.45 || energy > 0.65 {
                Style::FilterReverb
            } else if left.tags.drums.max(right.tags.drums) < 0.005 {
                Style::BeatFade
            } else { Style::BassSwap };
            candidates.push(Candidate { end, cue, style, score });
        }
    }
    candidates.sort_by(|a,b| b.score.total_cmp(&a.score));
    let mut per_exit = HashMap::<u32,usize>::new();
    candidates.retain(|candidate| {
        let count = per_exit.entry(candidate.end.to_bits()).or_default();
        *count += 1;
        *count <= 3
    });
    candidates.truncate(30);
    candidates
}

fn decoder(buffer: &Arc<Buf>, at: f32) -> Result<Decoder> {
    let mut source = Decoder::new(buffer.reader()).map_err(|error| error.to_string())?;
    if at > 0.0 { source.try_seek(Duration::from_secs_f32(at)).map_err(|error| error.to_string())?; }
    Ok(source)
}

fn shared_tempo(plan: &mut Plan, seconds: u8) {
    if let Some(tempo) = plan.tempo {
        let native_length = plan.end-plan.start;
        let scale = (1.0+1.0/tempo.ratio)*0.5;
        let length = (native_length/scale).min(f32::from(seconds));
        let shift = (native_length-length*scale).max(0.0);
        let leaving = super::tempo::Tempo { ratio: 1.0, end_ratio: 1.0/tempo.ratio, hold: 0.0, release: length };
        let entering = super::tempo::Tempo { ratio: tempo.ratio, end_ratio: 1.0, hold: 0.0, release: length };
        let cut = leaving.output_time(plan.lead_in+(native_length-plan.lead_in)*plan.mix.swap-shift);
        plan.start += shift;
        plan.end = plan.start+length;
        plan.cue += shift*tempo.ratio;
        plan.lead_in = entering.output_time((plan.lead_in*tempo.ratio-shift*tempo.ratio).max(0.0));
        plan.mix.swap = ((cut-plan.lead_in)/(length-plan.lead_in).max(0.1)).clamp(0.15,0.85);
        plan.tempo = Some(entering);
        plan.outgoing_tempo = Some(leaving);
    }
}

pub(crate) fn prepare(current: &Arc<Buf>, next: &Arc<Buf>, duration: f32, next_duration: f32, position: f32, seconds: u8, active: impl Fn() -> bool) -> Result<Prepared> {
    let a = song_map::read(current, duration, &active)?;
    let b = song_map::read(next, next_duration, &active)?;
    let mut outgoing = HashMap::new();
    let mut incoming = HashMap::new();
    let mut chosen = None;
    let mut high = f32::NEG_INFINITY;
    for candidate in choose(&a, &b, duration, next_duration, position, seconds) {
        if !super::models::ready() || !active() { return Err("Расширенный автомикс выключен".into()); }
        let end = candidate.end;
        let base_cue = candidate.cue;
        let out = outgoing.entry(end.to_bits()).or_insert_with(|| {
            let first = (end-EDGE_SECONDS).max(0.0);
            let source = decoder(current, first).ok()?;
            let (rate, channels) = (source.sample_rate(), source.channels());
            let take = ((end-first)*rate as f32).round() as usize * usize::from(channels);
            Edge::read(source.take(take),rate,channels,first)
        });
        let entering = incoming.entry(base_cue.to_bits()).or_insert_with(|| {
            let source = decoder(next,base_cue).ok()?;
            let (rate,channels) = (source.sample_rate(),source.channels());
            Edge::read(source,rate,channels,0.0)
        });
        let (Some(out),Some(entering)) = (out.as_ref(),entering.as_ref()) else { continue };
        let Some(mut plan) = analysis::plan_advanced(out,entering,end,next_duration-base_cue,seconds) else { continue };
        let rhythm = analysis::refine(out,entering,&mut plan);
        shared_tempo(&mut plan,seconds);
        let continuity=analysis::continuity(out,entering,&plan);
        plan.cue += base_cue;
        let length = plan.end-plan.start;
        if plan.start <= position || length < 0.5 { continue; }
        let leaving = |t: f32| plan.outgoing_tempo.map_or(t*length, |tempo| tempo.media_time(t*length));
        let entering = |t: f32| plan.tempo.map_or(t*length, |tempo| tempo.media_time(t*length));
        let fit = a.passage(plan.start, leaving).compare(&b.passage(plan.cue, entering));
        let locked = plan.beat.is_some() && plan.incoming_beat.is_some() && !plan.tempo_mismatch;
        let phrase = if locked {
            a.phrase_fit(plan.start+leaving(1.0),plan.beat.unwrap(),plan.meter)
                + b.phrase_fit(plan.cue,plan.incoming_beat.unwrap(),plan.meter)
        } else { 0.0 };
        let score = -continuity + phrase * 0.24 + candidate.score * 0.65 + fit + rhythm + 1.3 * length / f32::from(seconds)
            + if locked { 0.55 } else { 0.0 }
            - if plan.key_clash { 0.75 } else { 0.0 }
            - plan.tempo.map_or(0.0,|tempo| tempo.ratio.ln().abs()*1.25)
            - 0.032 * (plan.cue - 12.0).max(0.0)
            - 0.016 * (duration - plan.start - leaving(1.0) - 14.0).max(0.0);
        if score <= high { continue; }
        let left = a.window(plan.start+leaving(0.5));
        let right = b.window(plan.cue+entering(0.5));
        let mut style = candidate.style;
        if plan.beat.is_some() && length >= 3.0 {
            if left.tags.voice > 0.15 && right.tags.voice > 0.15 {
                style = if left.tags.voice*left.energy > right.tags.voice*right.energy { Style::VocalA } else { Style::VocalB };
            } else if matches!(style,Style::BeatFade) && plan.mix.bass { style = Style::BassSwap; }
        } else if matches!(style,Style::VocalA|Style::VocalB) { style = Style::FilterReverb; }
        high = score;
        chosen = Some((plan,style));
    }
    let (plan,mut style) = chosen.ok_or("Нет подходящих участков для сведения")?;
    #[cfg(test)]
    println!("chosen section voice/drums: outgoing {:.4}/{:.4}, incoming {:.4}/{:.4}",
        a.window(plan.start).tags.voice,a.window(plan.start).tags.drums,b.window(plan.cue).tags.voice,b.window(plan.cue).tags.drums);
    let mut intro = decoder(next, plan.cue)?;
    if let Some(tempo) = plan.tempo { intro = intro.match_tempo(tempo).ok_or("Не удалось подстроить темп")?; }
    let rate = intro.sample_rate();
    let channels = usize::from(intro.channels());
    if !(1..=2).contains(&channels) { return Err("Не поддерживается многоканальное сведение".into()); }
    let length = plan.end-plan.start;
    let count = ((length + 0.12) * rate as f32).round() as usize * channels;
    let input: Vec<_> = intro.by_ref().take(count).collect();
    if input.len() < count { return Err("Недостаточно аудио для перехода".into()); }
    let mut source = decoder(current, plan.start)?;
    if let Some(tempo) = plan.outgoing_tempo { source = source.match_tempo(tempo).ok_or("Не удалось подстроить темп текущего трека")?; }
    let left_rate = source.sample_rate();
    let left_ch = usize::from(source.channels());
    if !(1..=2).contains(&left_ch) { return Err("Не поддерживается многоканальное сведение".into()); }
    let out_count = ((length+0.12) * left_rate as f32).ceil() as usize * left_ch;
    let left: Vec<_> = source.take(out_count).collect();
    let left = spectral::resample(&left, left_ch, left_rate, rate);
    let left: Vec<_> = (0..input.len()/channels).flat_map(|i| (0..channels).map({ let left = &left; move |ch| {
        if channels == 1 && left_ch == 2 { (left.get(i*2).copied().unwrap_or(0.0)+left.get(i*2+1).copied().unwrap_or(0.0))*0.5 }
        else { left.get(i*left_ch+ch.min(left_ch-1)).copied().unwrap_or(0.0) }
    }})).collect();
    if plan.key_clash { style = Style::FilterReverb; }
    let separate = length >= 2.0;
    let (va,vb) = if separate || matches!(style,Style::VocalA|Style::VocalB) {
        let va = spectral::vocals(&left,rate,channels,&active)?;
        let vb = spectral::vocals(&input,rate,channels,&active)?;
        let rms = |samples: &[f32]| (samples.iter().map(|x| x*x).sum::<f32>() / samples.len().max(1) as f32).sqrt();
        let left_voice = rms(&va)/rms(&left).max(0.001);
        let right_voice = rms(&vb)/rms(&input).max(0.001);
        #[cfg(test)]
        println!("separated vocal RMS ratios: {left_voice:.3}/{right_voice:.3}");
        if !plan.key_clash && left_voice > 0.18 && right_voice > 0.18 {
            style = if right_voice*rms(&input) >= left_voice*rms(&left)*0.8 { Style::VocalB } else { Style::VocalA };
        } else if matches!(style,Style::VocalA|Style::VocalB) {
            style = if plan.mix.bass { Style::BassSwap } else { Style::BeatFade };
        }
        (Some(va),Some(vb))
    } else { (None,None) };
    if !plan.key_clash && plan.tempo.is_some_and(|tempo| (tempo.ratio-1.0).abs()>0.12) && style == Style::VocalB {
        style = Style::BassSwap;
    }
    let bridge = if separate { bridge::plan(&plan,style) } else { None };
    #[cfg(test)]
    if let Some(bridge) = bridge { println!("stem mix {bridge:?}"); }
    let beds = if bridge.is_some() {
        let a: Vec<_> = left.iter().zip(va.as_ref().unwrap()).map(|(x,v)| x-v).collect();
        let b: Vec<_> = input.iter().zip(vb.as_ref().unwrap()).map(|(x,v)| x-v).collect();
        Some((spectral::harmonic(&a,rate,channels,&active)?,spectral::harmonic(&b,rate,channels,&active)?))
    } else { None };
    let layers = beds.as_ref().map(|(a,b)| (a.as_slice(),b.as_slice()));
    let voices = va.as_deref().zip(vb.as_deref());
    let (mut mixed, style) = if let (Some(bridge),Some((va,vb)),Some((ha,hb))) = (bridge,voices,layers) {
        use super::arrangement::Deck;
        bridge.select(Deck { pcm:&left,vocals:va,harmonic:ha },Deck { pcm:&input,vocals:vb,harmonic:hb },rate,channels,&active)?
    } else {
        render(&left, &input, voices, layers, Render { rate, channels, length, style, swap: plan.mix.swap, beat: plan.beat, bridge })?
    };
    if !active() { return Err("Подготовка сведения отменена".into()); }
    mixed.extend(intro.by_ref().take(4 * rate as usize * channels));
    if mixed.iter().any(|x| !x.is_finite()) { return Err("Некорректный звук при возврате темпа".into()); }
    limit(&mut mixed,rate,channels);
    intro.replace_intro(mixed);
    Ok(Prepared { plan, intro, style })
}

fn smooth(a: f32, b: f32, t: f32) -> f32 {
    let x = ((t-a)/(b-a)).clamp(0.0,1.0);
    x*x*(3.0-2.0*x)
}

struct Render {
    rate: u32,
    channels: usize,
    length: f32,
    style: Style,
    swap: f32,
    beat: Option<f32>,
    bridge: Option<Bridge>,
}

fn render(a: &[f32], b: &[f32], vocals: Option<(&[f32], &[f32])>, beds: Option<(&[f32], &[f32])>, parameters: Render) -> Result<(Vec<f32>, Style)> {
    let Render { rate, channels, length, style, swap, beat, bridge } = parameters;
    if !(1..=2).contains(&channels) || a.len() != b.len() || !a.len().is_multiple_of(channels) { return Err("Несовместимые буферы сведения".into()); }
    let (va, vb) = vocals.unwrap_or((&[], &[]));
    if matches!(style, Style::VocalA | Style::VocalB) && (va.len() != a.len() || vb.len() != b.len()) {
        return Err("Для этого перехода требуется разделение вокала".into());
    }
    if let Some(bridge) = bridge {
        let vocals = vocals.ok_or("Для перехода нужны отдельные голос и сопровождение")?;
        let beds = beds.ok_or("Для перехода нужны гармонические слои")?;
        let (mut result, style) = bridge.render(a,b,vocals,beds,rate,channels)?;
        limit(&mut result,rate,channels);
        return Ok((result,style));
    }
    let alpha = 1.0 - (-std::f32::consts::TAU * 160.0 / rate as f32).exp();
    let mut low_a = [0.0;2];
    let mut low_b = [0.0;2];
    let mut filtered = [0.0;2];
    let delays = [0.0297,0.0371,0.0411,0.0437];
    let mut reverb: Vec<Vec<f32>> = delays.iter().map(|delay| vec![0.0; (rate as f32 * delay).round() as usize * channels]).collect();
    let mut rev_pos = [0;4];
    let echo_frames = (beat.unwrap_or(0.5)*0.5 * rate as f32).round().max(1.0) as usize;
    let mut echo = vec![0.0; echo_frames*channels];
    let mut echo_pos = 0;
    let mut result = Vec::with_capacity(a.len());
    let swap = swap.clamp(0.25,0.75);
    for frame in 0..a.len()/channels {
        let t = frame as f32 / rate as f32 / length;
        let main = smooth(0.0,1.0,t);
        let pivot = smooth(swap-0.08,swap+0.08,t);
        let finish = smooth(0.82,1.0,t);
        let enter = smooth(0.0,0.22,t);
        let filter_alpha = 1.0 - (-std::f32::consts::TAU * (18_000.0 * (0.012_f32).powf(main)) / rate as f32).exp();
        for ch in 0..channels {
            let i = frame*channels+ch;
            let x = a[i];
            let y = b[i];
            low_a[ch] += alpha*(x-low_a[ch]);
            low_b[ch] += alpha*(y-low_b[ch]);
            let mut sample = match style {
                Style::BassSwap => (x-low_a[ch])*(1.0-main) + low_a[ch]*(1.0-pivot) + (y-low_b[ch])*main + low_b[ch]*pivot,
                Style::VocalA => {
                    let av = va[i];
                    let bv = vb[i];
                    (x-av)*(1.0-enter) + av*(1.0-pivot) + (y-bv)*enter + bv*pivot
                }
                Style::VocalB => {
                    let av = va[i];
                    let bv = vb[i];
                    (x-av)*(1.0-pivot) + av*(1.0-enter) + (y-bv)*pivot + bv*enter
                }
                Style::FilterReverb => {
                    filtered[ch] += filter_alpha * (x-filtered[ch]);
                    let mut wet = 0.0;
                    for (n, line) in reverb.iter_mut().enumerate() {
                        let at = (rev_pos[n]+ch)%line.len();
                        wet += line[at]*0.25;
                        line[at] = filtered[ch] * (1.0-main) + line[at]*0.62;
                    }
                    filtered[ch]*(1.0-main) + wet*0.35*enter*(1.0-finish) + y*main
                }
                Style::BeatFade => {
                    let old = echo[(echo_pos+ch)%echo.len()];
                    let write_at = (echo_pos+ch)%echo.len();
                    echo[write_at] = x*(1.0-pivot)+old*0.4;
                    x*(1.0-pivot) + y*pivot + old*0.22*enter*(1.0-finish)
                }
            };
            if matches!(style, Style::VocalA | Style::VocalB) {
                sample = x*(1.0-enter) + sample*enter;
                sample = sample*(1.0-finish) + y*finish;
            }
            if t >= 1.0 { sample = y; }
            if !sample.is_finite() { return Err("Некорректный звук после сведения".into()); }
            result.push(sample);
        }
        for (n, line) in reverb.iter().enumerate() { rev_pos[n] = (rev_pos[n]+channels)%line.len(); }
        echo_pos = (echo_pos+channels)%echo.len();
    }
    limit(&mut result,rate,channels);
    Ok((result,style))
}

pub(super) fn limit(result: &mut [f32], rate: u32, channels: usize) {
    let window = (rate as usize/100).max(1)*channels;
    let targets: Vec<_> = super::meter::peaks(result, channels, window).into_iter()
        .map(|peak| (0.974/peak.max(0.001)).min(1.0)).collect();
    let gains: Vec<_> = (0..targets.len()).map(|i| targets[i.saturating_sub(2)..=(i+2).min(targets.len()-1)]
        .iter().copied().fold(1.0_f32, f32::min)).collect();
    for (n, block) in result.chunks_mut(window).enumerate() {
        let left = gains[n.saturating_sub(1)].min(gains[n]);
        let right = gains[(n+1).min(gains.len()-1)].min(gains[n]);
        let count = block.len()/channels;
        for (frame, samples) in block.chunks_exact_mut(channels).enumerate() {
            let gain = left + (right-left)*frame as f32/count as f32;
            for sample in samples { *sample *= gain; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_planning_uses_vocal_and_percussion_maps_to_select_a_stem_transition() {
        let map = |voice, drums| Map { windows: (0..400).map(|i| song_map::Window {
            at: i as f32 * 0.48, energy: 0.15, change: if i % 32 == 0 { 1.0 } else { 0.0 },
            tags: super::super::models::Tags { voice, drums, genre: [0.2;31], moods: [0.2;6], ..Default::default() }, ..Default::default()
        }).collect() };
        let a = map(0.9,0.3);
        let b = map(0.05,0.9);
        let choices = choose(&a,&b,190.0,190.0,80.0,12);
        let first = &choices[0];
        assert_eq!(first.style,Style::VocalA);
        assert!(first.end > 123.0 && first.end <= 190.0 && first.cue <= 85.5);
        assert_eq!(choose(&b,&a,190.0,190.0,80.0,12)[0].style,Style::VocalB);
        assert!(choose(&a,&b,190.0,190.0,189.5,12).is_empty());
    }

    #[test]
    fn styles_change_the_mix_and_finish_at_the_original_incoming_audio() {
        let rate = 8000;
        let a: Vec<_> = (0..rate*3).flat_map(|i| [(i as f32*0.1).sin()*0.8, (i as f32*0.3).sin()*0.7]).collect();
        let b: Vec<_> = a.iter().rev().map(|x| x*0.9).collect();
        let va: Vec<_> = a.iter().map(|x| x*0.7).collect();
        let vb: Vec<_> = b.iter().map(|x| x*0.7).collect();
        let mut outputs = Vec::new();
        for style in [Style::BassSwap, Style::FilterReverb, Style::BeatFade, Style::VocalA, Style::VocalB] {
            let out = render(&a,&b,Some((&va,&vb)),None,Render { rate, channels: 2, length: 2.0, style, swap: 0.5, beat: Some(0.5), bridge: None }).unwrap().0;
            assert_eq!(out.len(),b.len());
            assert!(out.iter().all(|x| x.is_finite() && x.abs() < 1.0));
            for i in rate as usize * 5..out.len() { assert!((out[i]-b[i]).abs()<0.00001); }
            outputs.push(out);
        }
        for i in 0..outputs.len() { for j in i+1..outputs.len() {
            let difference: f32 = outputs[i].iter().zip(&outputs[j]).map(|(a,b)| (a-b).abs()).sum();
            assert!(difference > 100.0, "{i}, {j}: {difference}");
        }}
        assert!(render(&a,&b,None,None,Render { rate, channels: 2, length: 2.0, style: Style::VocalA, swap: 0.5, beat: None, bridge: None }).is_err());
    }

    #[test]
    fn varying_tempo_and_density_keep_the_render_finite_and_restore_the_recording() {
        let rate = 8000;
        let tempos = [72.0, 83.0, 90.0, 101.0, 112.0, 120.0, 128.0, 140.0, 155.0, 174.0];
        let length = 4.0;
        let frames = 34000;
        let deck = |bpm: f32, lead: bool, pitch: f32| {
            let mut pcm = Vec::with_capacity(frames);
            let mut vocals = Vec::with_capacity(frames);
            let mut harmonic = Vec::with_capacity(frames);
            for i in 0..frames {
                let t = i as f32 / rate as f32;
                let phase = t % (60.0 / bpm);
                let kick = 0.62 * (-phase * 32.0).exp() * (phase * std::f32::consts::TAU * 68.0).sin();
                let voice = if lead && (t * 1.4).fract() < 0.75 { 0.21 * (t * 1770.0).sin() } else { 0.0 };
                let chord = 0.22 * (t * pitch).sin();
                vocals.push(voice);
                harmonic.push(chord);
                pcm.push(voice + chord + kick);
            }
            (pcm, vocals, harmonic)
        };
        for (i, left) in tempos.into_iter().enumerate() {
            for (j, right) in tempos.into_iter().enumerate() {
                let ratio = left / right;
                let mut plan = Plan::basic(4,12.0,12.0);
                plan.mix.swap = 0.5;
                plan.beat = Some(60.0 / left);
                plan.incoming_beat = Some(60.0 / right);
                plan.tempo_mismatch = !(0.7..=1.5).contains(&ratio);
                plan.key_clash = (i + j).is_multiple_of(3);
                if !plan.tempo_mismatch && left != right {
                    plan.outgoing_tempo = Some(super::super::tempo::Tempo { ratio: 1.0, end_ratio: 1.0/ratio, hold: 0.0, release: length });
                }
                let (a, va, ha) = deck(left, i.is_multiple_of(2), 1382.0);
                let (b, vb, hb) = deck(right, j.is_multiple_of(2), 1843.0);
                let style = Style::BassSwap;
                let bridge = bridge::plan(&plan,style);
                let (out, selected) = render(&a,&b,Some((&va,&vb)),Some((&ha,&hb)),
                    Render { rate, channels: 1, length, style, swap: 0.5, beat: plan.beat, bridge }).unwrap();
                assert_eq!(out.len(),frames);
                assert!(out.iter().all(|v| v.is_finite() && v.abs() < 1.0));
                assert_eq!(&out[33000..], &b[33000..]);
                if plan.tempo_mismatch || plan.key_clash { assert_eq!(selected, Style::FilterReverb); }
                for block in out.as_chunks::<1600>().0 {
                    assert!(block.iter().map(|x| x*x).sum::<f32>() > 1.6, "{left}/{right}");
                }
            }
        }
    }
}
