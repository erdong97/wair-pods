//! The hotkeys' confirmation sounds (`Sounds.cs`): soft, low chimes in the manner of the AirPods'
//! own noise control tones, synthesized at the output's rate and played by
//! [`wair_win::sound::play`]. On rises a fifth (E4 to B4), Off falls back down it. Standard is one
//! warm G4; Voice Isolation glides down into a pure A4 (focusing in); Wide Spectrum spreads C4, G4
//! and E5 across left, centre and right (opening up). Error is two low, muted taps.

use std::f64::consts::PI;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    On,
    Off,
    Standard,
    VoiceIsolation,
    WideSpectrum,
    Error,
}

/// The loudest sample, after normalizing.
const PEAK: f32 = 0.25;

// (frequency ratio, level) per partial.
const WARM: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.18), (3.0, 0.04)];
const SOFT: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.1)];
const PURE: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.04)];
const THUD: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.25), (3.0, 0.06)];

struct Voice {
    start: f64,
    freq: f64,
    length: f64,
    gain: f64,
    decay: f64,
    partials: &'static [(f64, f64)],
    pan: f64,
    glide_from: f64,
    glide_time: f64,
}

const fn voice(start: f64, freq: f64, length: f64, gain: f64, decay: f64, partials: &'static [(f64, f64)]) -> Voice {
    Voice { start, freq, length, gain, decay, partials, pan: 0.0, glide_from: 0.0, glide_time: 0.0 }
}

fn score(cue: Cue) -> Vec<Voice> {
    match cue {
        Cue::On => vec![voice(0.0, 329.63, 0.34, 0.8, 0.2, WARM), voice(0.09, 493.88, 0.46, 0.85, 0.26, WARM)],
        Cue::Off => vec![voice(0.0, 493.88, 0.3, 0.7, 0.18, SOFT), voice(0.09, 329.63, 0.44, 0.8, 0.24, SOFT)],
        Cue::Standard => vec![voice(0.0, 392.0, 0.45, 0.9, 0.24, WARM)],
        Cue::VoiceIsolation => vec![Voice { glide_from: 587.33, glide_time: 0.09, ..voice(0.0, 440.0, 0.48, 0.9, 0.26, PURE) }],
        Cue::WideSpectrum => vec![
            voice(0.0, 261.63, 0.56, 0.55, 0.3, WARM),
            Voice { pan: -0.6, ..voice(0.05, 392.0, 0.52, 0.45, 0.28, WARM) },
            Voice { pan: 0.6, ..voice(0.1, 659.25, 0.48, 0.35, 0.24, WARM) },
        ],
        Cue::Error => vec![
            Voice { glide_from: 207.65, glide_time: 0.04, ..voice(0.0, 196.0, 0.16, 0.9, 0.07, THUD) },
            Voice { glide_from: 185.0, glide_time: 0.04, ..voice(0.14, 174.61, 0.22, 0.8, 0.09, THUD) },
        ],
    }
}

/// Interleaved float stereo at `rate`, peak-normalized to [`PEAK`].
pub fn render(cue: Cue, rate: u32) -> Vec<f32> {
    let voices = score(cue);
    let end = voices.iter().map(|v| v.start + v.length).fold(0.0, f64::max);
    let frames = ((end + 0.02) * f64::from(rate)) as usize;
    let (mut left, mut right) = (vec![0f32; frames], vec![0f32; frames]);
    for v in &voices {
        mix(&mut left, &mut right, v, rate);
    }
    let peak = left.iter().chain(&right).fold(0f32, |m, s| m.max(s.abs()));
    let scale = if peak > 0.0 { PEAK / peak } else { 0.0 };
    left.iter().zip(&right).flat_map(|(l, r)| [l * scale, r * scale]).collect()
}

/// Sine partials with an 8 ms raised-cosine attack and an exponential decay (higher partials
/// fade sooner), a 15 ms fade at the end so nothing clicks, an optional pitch glide into the note
/// and an equal-power pan.
fn mix(left: &mut [f32], right: &mut [f32], v: &Voice, rate: u32) {
    const ATTACK: f64 = 0.008;
    const FADE: f64 = 0.015;
    let rate = f64::from(rate);
    let first = (v.start * rate) as usize;
    let count = ((v.length * rate) as usize).min(left.len().saturating_sub(first));
    let angle = (v.pan + 1.0) * PI / 4.0;
    let (gain_left, gain_right) = (angle.cos() * v.gain, angle.sin() * v.gain);
    let mut phases = vec![0f64; v.partials.len()];
    for n in 0..count {
        let t = n as f64 / rate;
        let freq = if v.glide_time > 0.0 && t < v.glide_time {
            v.glide_from + (v.freq - v.glide_from) * (t / v.glide_time * PI / 2.0).sin()
        } else {
            v.freq
        };
        let mut envelope = if t < ATTACK { 0.5 - 0.5 * (PI * t / ATTACK).cos() } else { 1.0 };
        let remaining = v.length - t;
        if remaining < FADE {
            envelope *= remaining / FADE;
        }
        let mut sample = 0.0;
        for (phase, &(ratio, level)) in phases.iter_mut().zip(v.partials) {
            *phase += 2.0 * PI * freq * ratio / rate;
            sample += phase.sin() * level * (-t * (1.0 + 0.6 * (ratio - 1.0)) / v.decay).exp();
        }
        sample *= envelope;
        left[first + n] += (sample * gain_left) as f32;
        right[first + n] += (sample * gain_right) as f32;
    }
}

/// Plays the cue on the default output; returns at once.
pub fn play(cue: Cue) { wair_win::sound::play("hotkey cue", move |rate| render(cue, rate)) }

/// Loudest sample for the sound-check test tone, clear enough to verify playback without startling.
const TEST_PEAK: f32 = 0.5;
/// Windows built-in notification WAVs, tried in order for the manual "Check sound" action.
const WINDOWS_TEST_WAVS: &[&str] = &[
    "Windows Background.wav",
    "Windows Ding.wav",
    "chimes.wav",
    "ding.wav",
];

/// Plays the Windows system sound on the default output (falling back to a synthesized stereo chime
/// if the system media files are unavailable) via WASAPI so low-latency keep-alive keeps running.
pub fn play_test_sound() { wair_win::sound::play("sound check", render_test_sound) }

fn render_test_sound(rate: u32) -> Vec<f32> {
    if let Some(dir) = std::env::var_os("WINDIR").map(std::path::PathBuf::from) {
        let media = dir.join("Media");
        for name in WINDOWS_TEST_WAVS {
            if let Ok(bytes) = std::fs::read(media.join(name))
                && let Some(stereo) = parse_wav_stereo(&bytes, rate)
            {
                return stereo;
            }
        }
    }
    let mut fallback = render(Cue::WideSpectrum, rate);
    let scale = TEST_PEAK / PEAK;
    for s in &mut fallback {
        *s *= scale;
    }
    fallback
}

/// Parses an uncompressed 16-bit PCM WAV (mono or stereo) into interleaved stereo floats
/// resampled to `target_rate` and capped/normalized to [`TEST_PEAK`].
fn parse_wav_stereo(bytes: &[u8], target_rate: u32) -> Option<Vec<f32>> {
    if target_rate == 0 || bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12;
    let mut fmt: Option<(u16, u32)> = None;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let start = pos + 8;
        let end = start.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        match id {
            b"fmt " if size >= 16 => {
                let audio_fmt = u16::from_le_bytes([bytes[start], bytes[start + 1]]);
                let channels = u16::from_le_bytes([bytes[start + 2], bytes[start + 3]]);
                let sample_rate = u32::from_le_bytes(bytes[start + 4..start + 8].try_into().ok()?);
                let bits = u16::from_le_bytes([bytes[start + 14], bytes[start + 15]]);
                if audio_fmt != 1 || !(channels == 1 || channels == 2) || bits != 16 || sample_rate == 0 {
                    return None;
                }
                fmt = Some((channels, sample_rate));
            }
            b"data" => data = Some(&bytes[start..end]),
            _ => {}
        }
        pos = end + (size & 1);
    }
    let (channels, src_rate) = fmt?;
    let pcm = data?;
    let frame_bytes = usize::from(channels) * 2;
    let src_frames = pcm.len() / frame_bytes;
    if src_frames == 0 {
        return None;
    }
    let read_sample = |frame: usize, ch: usize| -> f32 {
        let off = frame * frame_bytes + ch * 2;
        f32::from(i16::from_le_bytes([pcm[off], pcm[off + 1]])) / 32768.0
    };
    let mut stereo = Vec::with_capacity(src_frames * 2);
    for f in 0..src_frames {
        let l = read_sample(f, 0);
        let r = if channels == 2 { read_sample(f, 1) } else { l };
        stereo.push(l);
        stereo.push(r);
    }
    let out = if src_rate == target_rate {
        stereo
    } else {
        let out_frames = ((src_frames as u64 * u64::from(target_rate)) / u64::from(src_rate)) as usize;
        if out_frames == 0 {
            return None;
        }
        let ratio = f64::from(src_rate) / f64::from(target_rate);
        let mut resampled = Vec::with_capacity(out_frames * 2);
        for i in 0..out_frames {
            let src_pos = i as f64 * ratio;
            let idx = (src_pos as usize).min(src_frames - 1);
            let next = (idx + 1).min(src_frames - 1);
            let frac = (src_pos - idx as f64) as f32;
            let l = stereo[idx * 2] + (stereo[next * 2] - stereo[idx * 2]) * frac;
            let r = stereo[idx * 2 + 1] + (stereo[next * 2 + 1] - stereo[idx * 2 + 1]) * frac;
            resampled.push(l);
            resampled.push(r);
        }
        resampled
    };
    let peak = out.iter().fold(0f32, |m, s| m.max(s.abs()));
    if peak <= 0.0 {
        return None;
    }
    let scale = if peak > TEST_PEAK { TEST_PEAK / peak } else { (TEST_PEAK / peak).min(1.5) };
    Some(out.into_iter().map(|s| s * scale).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_wav(channels: u16, sample_rate: u32, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let block_align = channels * 2;
        let byte_rate = sample_rate * u32::from(block_align);
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn parse_wav_handles_mono_stereo_resampling_and_bad_input() {
        let mono = test_wav(1, 24_000, &[0, 16_384, -16_384, 0]);
        let parsed = parse_wav_stereo(&mono, 48_000).unwrap();
        assert_eq!(parsed.len(), 16);
        assert_eq!(parsed[0], parsed[1]);
        let peak = parsed.iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak > 0.0 && peak <= TEST_PEAK + 1e-4);

        let stereo = test_wav(2, 48_000, &[0, 32_767, -32_767, 0]);
        let parsed = parse_wav_stereo(&stereo, 48_000).unwrap();
        assert_eq!(parsed.len(), 4);
        assert!((parsed[1] - TEST_PEAK).abs() < 1e-3);

        assert!(parse_wav_stereo(b"not a wav", 48_000).is_none());
        assert!(parse_wav_stereo(&mono[..20], 48_000).is_none());
        assert!(parse_wav_stereo(&mono, 0).is_none());
    }

    #[test]
    fn cues_are_short_and_peak_at_a_quarter() {
        for cue in [Cue::On, Cue::Off, Cue::Standard, Cue::VoiceIsolation, Cue::WideSpectrum, Cue::Error] {
            let s = render(cue, 48_000);
            let seconds = s.len() as f32 / 2.0 / 48_000.0;
            assert!(seconds > 0.2 && seconds < 0.7, "{cue:?}: {seconds} s");
            let peak = s.iter().fold(0f32, |m, x| m.max(x.abs()));
            assert!((peak - PEAK).abs() < 1e-4, "{cue:?}: peak {peak}");
            // Ends in silence: no click.
            assert!(s[s.len() - 2..].iter().all(|x| x.abs() < 1e-3), "{cue:?}");
        }
        // Wide Spectrum spreads across the sides.
        let wide = render(Cue::WideSpectrum, 44_100);
        let (l, r): (Vec<f32>, Vec<f32>) = wide.as_chunks::<2>().0.iter().map(|p| (p[0], p[1])).unzip();
        assert_ne!(l, r);
    }
}
