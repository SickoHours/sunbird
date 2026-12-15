//! The voice behind `ui.speak` and `ui.speech-voices`: the operating
//! system's own speech voices, spoken one utterance at a time from a worker
//! thread so lines queue instead of talking over each other.
//!
//! Windows speaks through PowerShell's System.Speech (the same hidden helper
//! process shape the Linux sound player uses), Linux through espeak-ng or
//! espeak when one is installed, macOS through `say`. No helper window ever
//! shows: every child runs with no window of its own.

use std::{
   process::Command,
   sync::{
      OnceLock,
      mpsc,
   },
};

use phoenix_runtime::{
   SpeechVoice,
   UiRefusal,
};

/// One queued utterance.
struct Job {
   text:   String,
   voice:  Option<String>,
   volume: u8,
   rate:   f32,
}

/// The queue's sending half, started on first use.
static QUEUE: OnceLock<mpsc::Sender<Job>> = OnceLock::new();

/// The enumerated voices, read once: listing them starts a helper process.
static VOICES: OnceLock<Option<Vec<SpeechVoice>>> = OnceLock::new();

/// Queues `text` to be spoken after anything already speaking.
pub fn speak(text: &str, voice: Option<&str>, volume: u8, rate: f32) -> Result<(), UiRefusal> {
   if text.is_empty() {
      return Err(UiRefusal::Failed);
   }
   let sender = QUEUE.get_or_init(|| {
      let (sender, receiver) = mpsc::channel::<Job>();
      std::thread::spawn(move || {
         for job in receiver {
            if let Err(err) = say(&job) {
               log::warn!("speak: {err:?}");
            }
         }
      });
      sender
   });
   sender
      .send(Job {
         text: text.to_owned(),
         voice: voice.filter(|voice| !voice.is_empty()).map(str::to_owned),
         volume,
         rate,
      })
      .map_err(|_| UiRefusal::Failed)
}

/// The voices the platform offers, read once per run.
pub fn voices() -> Result<Vec<SpeechVoice>, UiRefusal> {
   let found = VOICES.get_or_init(enumerate);
   found.clone().ok_or(UiRefusal::NotOnThisPlatform)
}

/// SAPI's rate scale (-10 to 10) for a speed multiplier.
#[must_use]
pub fn sapi_rate(rate: f32) -> i32 {
   if !rate.is_finite() || rate <= 0.0 {
      return 0;
   }
   #[expect(clippy::cast_possible_truncation, reason = "clamped to -10..=10")]
   let value = (5.0 * rate.log2()).round().clamp(-10.0, 10.0) as i32;
   value
}

/// Words per minute for a speed multiplier, for espeak and `say`.
#[must_use]
pub fn words_per_minute(rate: f32) -> u32 {
   if !rate.is_finite() || rate <= 0.0 {
      return 175;
   }
   #[expect(clippy::cast_possible_truncation, reason = "clamped to 80..=450")]
   let value = (175.0 * rate).round().clamp(80.0, 450.0) as u32;
   value
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn sapi_rate_matches_speed() {
      assert_eq!(sapi_rate(1.0), 0);
      assert_eq!(sapi_rate(2.0), 5);
      assert_eq!(sapi_rate(0.5), -5);
      assert_eq!(sapi_rate(100.0), 10);
      assert_eq!(sapi_rate(0.0), 0);
   }

   #[test]
   fn words_scale_and_clamp() {
      assert_eq!(words_per_minute(1.0), 175);
      assert_eq!(words_per_minute(2.0), 350);
      assert_eq!(words_per_minute(20.0), 450);
      assert_eq!(words_per_minute(0.01), 80);
      assert_eq!(words_per_minute(f32::NAN), 175);
   }
}

#[cfg(windows)]
fn say(job: &Job) -> Result<(), UiRefusal> {
   use std::os::windows::process::CommandExt as _;

   const CREATE_NO_WINDOW: u32 = 0x0800_0000;
   let script = "Add-Type -AssemblyName System.Speech; \
      $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
      $s.Volume = [int]$env:SUNBIRD_TTS_VOLUME; \
      $s.Rate = [int]$env:SUNBIRD_TTS_RATE; \
      $v = $env:SUNBIRD_TTS_VOICE; \
      if ($v) { try { $s.SelectVoice($v) } catch {} }; \
      $s.Speak($env:SUNBIRD_TTS_TEXT)";
   let mut command = Command::new("powershell");
   command
      .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
      .env("SUNBIRD_TTS_TEXT", &job.text)
      .env("SUNBIRD_TTS_VOLUME", job.volume.to_string())
      .env("SUNBIRD_TTS_RATE", sapi_rate(job.rate).to_string())
      .creation_flags(CREATE_NO_WINDOW);
   match &job.voice {
      Some(voice) => {
         command.env("SUNBIRD_TTS_VOICE", voice);
      },
      None => {
         command.env_remove("SUNBIRD_TTS_VOICE");
      },
   }
   run(command)
}

#[cfg(windows)]
fn enumerate() -> Option<Vec<SpeechVoice>> {
   use std::os::windows::process::CommandExt as _;

   const CREATE_NO_WINDOW: u32 = 0x0800_0000;
   let script = "Add-Type -AssemblyName System.Speech; \
      $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
      $d = $s.Voice.Name; \
      foreach ($v in $s.GetInstalledVoices()) { \
      $i = $v.VoiceInfo; \
      Write-Output ($i.Name + \"`t\" + $i.Culture.Name + \"`t\" + ($i.Name -eq $d)) }";
   let mut command = Command::new("powershell");
   command
      .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
      .creation_flags(CREATE_NO_WINDOW);
   let output = command.output().ok()?;
   if !output.status.success() {
      return None;
   }
   let text = String::from_utf8_lossy(&output.stdout);
   let voices: Vec<SpeechVoice> = text
      .lines()
      .filter_map(|line| {
         let mut fields = line.split('\t');
         let name = fields.next()?.trim().to_owned();
         if name.is_empty() {
            return None;
         }
         Some(SpeechVoice {
            id: name.clone(),
            lang: fields.next().unwrap_or_default().trim().to_owned(),
            is_default: fields.next().is_some_and(|flag| flag.trim() == "True"),
            name,
         })
      })
      .collect();
   (!voices.is_empty()).then_some(voices)
}

#[cfg(target_os = "linux")]
fn say(job: &Job) -> Result<(), UiRefusal> {
   let mut args: Vec<String> = Vec::new();
   if let Some(voice) = &job.voice {
      args.push("-v".to_owned());
      args.push(voice.clone());
   }
   args.push("-s".to_owned());
   args.push(words_per_minute(job.rate).to_string());
   args.push("-a".to_owned());
   args.push((u32::from(job.volume) * 2).to_string());
   args.push(job.text.clone());
   let mut last_error = UiRefusal::NotOnThisPlatform;
   for program in ["espeak-ng", "espeak"] {
      let mut command = Command::new(program);
      command.args(&args).stdin(std::process::Stdio::null());
      match run(command) {
         Ok(()) => return Ok(()),
         Err(UiRefusal::NotOnThisPlatform) => {},
         Err(err) => last_error = err,
      }
   }
   Err(last_error)
}

#[cfg(target_os = "linux")]
fn enumerate() -> Option<Vec<SpeechVoice>> {
   // espeak prints one voice per line: priority, language, age/gender, name,
   // file, other languages. The language code is what `-v` takes back, so one
   // voice per language is listed; variant voices share that code.
   let output = Command::new("espeak-ng")
      .arg("--voices")
      .stdin(std::process::Stdio::null())
      .output()
      .or_else(|_| Command::new("espeak").arg("--voices").output())
      .ok()?;
   if !output.status.success() {
      return None;
   }
   let text = String::from_utf8_lossy(&output.stdout);
   let mut seen = std::collections::HashSet::new();
   let mut voices = Vec::new();
   for line in text.lines() {
      let fields: Vec<&str> = line.split_whitespace().collect();
      if fields.len() < 3 || !fields[0].bytes().all(|b| b.is_ascii_digit()) {
         continue;
      }
      let lang = fields[1].to_owned();
      if !seen.insert(lang.clone()) {
         continue;
      }
      voices.push(SpeechVoice {
         id: lang.clone(),
         name: fields[2].to_owned(),
         lang,
         is_default: false,
      });
   }
   (!voices.is_empty()).then_some(voices)
}

#[cfg(target_os = "macos")]
fn say(job: &Job) -> Result<(), UiRefusal> {
   let mut command = Command::new("say");
   if let Some(voice) = &job.voice {
      command.args(["-v", voice]);
   }
   command
      .args(["-r", &words_per_minute(job.rate).to_string()])
      .arg(&job.text)
      .stdin(std::process::Stdio::null());
   run(command)
}

#[cfg(target_os = "macos")]
fn enumerate() -> Option<Vec<SpeechVoice>> {
   let output = Command::new("say")
      .args(["-v", "?"])
      .stdin(std::process::Stdio::null())
      .output()
      .ok()?;
   if !output.status.success() {
      return None;
   }
   let text = String::from_utf8_lossy(&output.stdout);
   let voices: Vec<SpeechVoice> = text
      .lines()
      .filter_map(|line| {
         let fields: Vec<&str> = line.split("  ").map(str::trim).filter(|field| !field.is_empty()).collect();
         let name = fields.first()?.to_owned();
         Some(SpeechVoice {
            id: name.clone(),
            lang: fields.get(1).map_or_else(String::new, |lang| lang.replace('_', "-")),
            is_default: false,
            name,
         })
      })
      .collect();
   (!voices.is_empty()).then_some(voices)
}

/// Runs one helper to completion. A missing helper is not on this platform;
/// any other failure to start or finish is a plain failure.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn run(mut command: Command) -> Result<(), UiRefusal> {
   match command.output() {
      Ok(output) if output.status.success() => Ok(()),
      Ok(_) => Err(UiRefusal::Failed),
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(UiRefusal::NotOnThisPlatform),
      Err(_) => Err(UiRefusal::Failed),
   }
}
