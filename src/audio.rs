use std::fs::File;
use std::io::BufReader;
use std::thread;

pub fn play_sound(path: String) {
    // The sound is optional, and an error here would print over the terminal UI.
    if !std::path::Path::new(&path).exists() {
        return;
    }
    thread::spawn(move || {
        // rodio requires the OutputStream to stay alive while playing.
        // It plays on the thread it's created on (mostly), or at least the stream handle must be kept.
        let (_stream, stream_handle) = match rodio::OutputStream::try_default() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Audio Error: Failed to get output stream: {}", e);
                return;
            }
        };

        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("Audio Error: Failed to open file '{}': {}", path, e);
                return;
            }
        };

        let source = match rodio::Decoder::new(BufReader::new(file)) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Audio Error: Failed to decode audio: {}", e);
                return;
            }
        };

        if let Err(e) = stream_handle.play_raw(rodio::Source::convert_samples(source)) {
            eprintln!("Audio Error: Failed to play sound: {}", e);
            return;
        }

        // Keep thread alive until finished?
        // rodio's play_raw is non-blocking on the handle, but we need to keep _stream alive.
        // A simple way is to sleep, or use Sink which controls playback better.
        // Let's use Sink.

        let sink = match rodio::Sink::try_new(&stream_handle) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Audio Error: Failed to create sink: {}", e);
                return;
            }
        };

        // Re-open file/decode for Sink (simpler)
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(_) => return, // Already logged
        };
        let source = match rodio::Decoder::new(BufReader::new(file)) {
            Ok(s) => s,
            Err(_) => return,
        };

        sink.append(source);
        sink.sleep_until_end();
    });
}

const CHIME_RATE: u32 = 48_000;

/// Plays the `!ping` chime. It is made here rather than loaded from a file, so
/// it can't go missing. Blocks until it has played.
pub fn play_chime() -> Result<(), String> {
    let (_stream, handle) = rodio::OutputStream::try_default().map_err(|e| e.to_string())?;
    let sink = rodio::Sink::try_new(&handle).map_err(|e| e.to_string())?;
    sink.append(rodio::buffer::SamplesBuffer::new(1, CHIME_RATE, chime()));
    sink.sleep_until_end();
    Ok(())
}

/// Two quick rising notes, played twice. Each fades in and out so it doesn't click.
fn chime() -> Vec<f32> {
    const NOTES: [f32; 4] = [880.0, 1318.5, 880.0, 1318.5];
    const NOTE_SECONDS: f32 = 0.18;
    const FADE_SECONDS: f32 = 0.01;
    const VOLUME: f32 = 0.5;

    let length = (NOTE_SECONDS * CHIME_RATE as f32) as usize;
    NOTES
        .iter()
        .flat_map(|note| {
            (0..length).map(move |i| {
                let t = i as f32 / CHIME_RATE as f32;
                let fade = (t.min(NOTE_SECONDS - t) / FADE_SECONDS).clamp(0.0, 1.0);
                (t * note * std::f32::consts::TAU).sin() * fade * VOLUME
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chime_is_audible_short_and_not_clipped() {
        let samples = chime();
        let seconds = samples.len() as f32 / CHIME_RATE as f32;
        assert!((0.3..2.0).contains(&seconds), "{seconds} s");
        let peak = samples.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        assert!((0.2..=0.9).contains(&peak), "peak {peak}");
        // Starting or ending away from zero makes a click.
        assert!(samples[0].abs() < 0.01 && samples[samples.len() - 1].abs() < 0.01);
    }
}
