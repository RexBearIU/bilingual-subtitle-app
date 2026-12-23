//! Gemini Live Translate engine (ADR-0024): one WebSocket replaces both the
//! local ASR sidecar and the translation worker.
//!
//! Audio goes up as 100 ms frames of 16 kHz s16le PCM. What comes back is
//! translated *speech*, which is discarded, plus two transcripts the app
//! actually uses: `inputTranscription` (source text) and `outputTranscription`
//! (translated text). Both arrive as **deltas**, roughly once a second, with no
//! turn boundaries (measured with `bench/probe_gemini_live.py`), so the
//! `Segmenter` below decides where one subtitle ends and the next begins.
//!
//! Audio leaves the machine on this path. That is the trade this engine makes
//! and why it is opt-in rather than the default.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::state;
use crate::types::{SubtitleMode, SubtitleTexts, SubtitleUpdate};

const URL: &str = "wss://generativelanguage.googleapis.com/ws/\
    google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const DEFAULT_MODEL: &str = "gemini-4-live-translate";

/// 100 ms at 16 kHz — the frame size the docs recommend.
const FRAME_SAMPLES: usize = 1600;
/// No new transcript text for this long ends the current subtitle.
const QUIET_MS: u64 = 1500;
/// A subtitle that runs on without punctuation is cut here anyway.
const MAX_LINE_MS: u64 = 10_000;
const MAX_LINE_CHARS: usize = 80;
/// The server closes a session after 120 s with no client message. Close it
/// ourselves a little earlier, and reopen when audio comes back.
const IDLE_CLOSE: Duration = Duration::from_secs(100);
/// After a failed connect, wait this long before trying again.
const RETRY_AFTER: Duration = Duration::from_secs(5);

// ── segmenting the transcript deltas into subtitles ─────────────────────────

/// One subtitle as it should be shown right now.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub id: u64,
    pub src: String,
    pub dst: String,
    pub src_lang: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub is_final: bool,
}

/// Accumulates transcript deltas and cuts them into subtitle lines.
///
/// The two transcripts are not aligned: a source delta often already holds the
/// start of the next sentence when the translation of the current one closes
/// (`깨야 되거든. 동대문` vs `一定要戴。`). So a line is closed by the *translated*
/// text reaching sentence-final punctuation, and any source text after the
/// source's own last sentence end is carried into the next line.
#[derive(Debug, Default)]
pub struct Segmenter {
    next_id: u64,
    src: String,
    dst: String,
    src_lang: String,
    started_ms: Option<u64>,
    last_text_ms: u64,
}

fn ends_sentence(s: &str) -> bool {
    s.trim_end()
        .chars()
        .last()
        .is_some_and(|c| matches!(c, '。' | '！' | '？' | '.' | '!' | '?' | '…'))
}

/// Byte index just past the last sentence-final mark in `s`, if any.
fn last_sentence_end(s: &str) -> Option<usize> {
    s.char_indices()
        .rev()
        .find(|(_, c)| matches!(c, '。' | '！' | '？' | '.' | '!' | '?' | '…'))
        .map(|(i, c)| i + c.len_utf8())
}

/// Gemini's language codes (`ko`, `en-US`, `cmn-Hant-TW`, …) folded onto the
/// three slots the overlay has.
pub fn fold_lang(code: &str) -> &'static str {
    let c = code.to_ascii_lowercase();
    if c.starts_with("ko") {
        "ko"
    } else if c.starts_with("zh") || c.starts_with("cmn") || c.starts_with("yue") {
        "zh"
    } else {
        "en"
    }
}

impl Segmenter {
    fn line(&self, now_ms: u64, is_final: bool) -> Line {
        Line {
            id: self.next_id,
            src: self.src.trim().to_string(),
            dst: self.dst.trim().to_string(),
            src_lang: self.src_lang.clone(),
            started_ms: self.started_ms.unwrap_or(now_ms),
            ended_ms: now_ms,
            is_final,
        }
    }

    fn is_empty(&self) -> bool {
        self.src.trim().is_empty() && self.dst.trim().is_empty()
    }

    /// Close the current line and start the next, carrying `carry` over.
    fn close(&mut self, now_ms: u64, carry: String) -> Line {
        let out = self.line(now_ms, true);
        self.next_id += 1;
        self.dst.clear();
        self.src = carry;
        self.started_ms = if self.src.trim().is_empty() { None } else { Some(now_ms) };
        out
    }

    /// Feed one server message's deltas. Returns the line to (re)display, if
    /// anything changed — final when this delta closed it.
    pub fn feed(
        &mut self,
        src: Option<(&str, Option<&str>)>,
        dst: Option<&str>,
        now_ms: u64,
    ) -> Option<Line> {
        let mut changed = false;
        if let Some((text, lang)) = src {
            if let Some(l) = lang.filter(|l| !l.is_empty()) {
                self.src_lang = fold_lang(l).to_string();
            }
            if !text.trim().is_empty() {
                self.src.push_str(text);
                changed = true;
            }
        }
        if let Some(text) = dst {
            if !text.trim().is_empty() {
                self.dst.push_str(text);
                changed = true;
            }
        }
        if !changed {
            return None;
        }
        self.last_text_ms = now_ms;
        self.started_ms.get_or_insert(now_ms);

        let started = self.started_ms.unwrap_or(now_ms);
        let too_long = now_ms.saturating_sub(started) >= MAX_LINE_MS
            || self.dst.chars().count() >= MAX_LINE_CHARS
            || self.src.chars().count() >= MAX_LINE_CHARS;

        if dst.is_some_and(|d| !d.trim().is_empty()) && ends_sentence(&self.dst) {
            // Source text past its own last sentence end belongs to the next line.
            let carry = match last_sentence_end(&self.src) {
                Some(i) if i < self.src.len() => self.src.split_off(i),
                _ => String::new(),
            };
            return Some(self.close(now_ms, carry));
        }
        if too_long {
            return Some(self.close(now_ms, String::new()));
        }
        Some(self.line(now_ms, false))
    }

    /// Close the line once the transcripts have gone quiet. Covers the case
    /// where no translation comes at all (source already in the target
    /// language) and speech that trails off without punctuation.
    pub fn tick(&mut self, now_ms: u64) -> Option<Line> {
        if self.is_empty() || now_ms.saturating_sub(self.last_text_ms) < QUIET_MS {
            return None;
        }
        Some(self.close(now_ms, String::new()))
    }

    /// Close whatever is open, e.g. on stop or a mode change.
    pub fn flush(&mut self, now_ms: u64) -> Option<Line> {
        (!self.is_empty()).then(|| self.close(now_ms, String::new()))
    }
}

// ── the session ─────────────────────────────────────────────────────────────

/// BCP-47 target for a subtitle mode. `none` still needs a target — the input
/// transcript is all that is shown, and the output is ignored.
pub fn target_code(mode: SubtitleMode) -> &'static str {
    match mode {
        SubtitleMode::Zh => "zh-Hant",
        SubtitleMode::ZhHans => "zh-Hans",
        SubtitleMode::Ko => "ko",
        SubtitleMode::En | SubtitleMode::NoTranslate => "en",
    }
}

pub fn setup_message(model: &str, target: &str) -> Value {
    json!({
        "setup": {
            "model": format!("models/{model}"),
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "translationConfig": { "targetLanguageCode": target },
            },
            "inputAudioTranscription": {},
            "outputAudioTranscription": {},
        }
    })
}

fn audio_message(frame: &[i16]) -> String {
    let mut bytes = Vec::with_capacity(frame.len() * 2);
    for s in frame {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    json!({ "realtimeInput": { "audio": {
        "mimeType": "audio/pcm;rate=16000",
        "data": base64::engine::general_purpose::STANDARD.encode(bytes),
    }}})
    .to_string()
}

struct Session {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    mode: SubtitleMode,
    last_sent: Instant,
    going_away: bool,
}

/// What a server message means to the worker.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed<'a> {
    pub src: Option<(&'a str, Option<&'a str>)>,
    pub dst: Option<&'a str>,
    pub go_away: bool,
}

pub fn parse(msg: &Value) -> Parsed<'_> {
    let sc = &msg["serverContent"];
    let tr = |k: &str| sc.get(k).map(|t| (t["text"].as_str().unwrap_or(""), t["languageCode"].as_str()));
    Parsed {
        src: tr("inputTranscription"),
        dst: tr("outputTranscription").map(|(t, _)| t),
        go_away: msg.get("goAway").is_some(),
    }
}

fn set_read_timeout(ws: &WebSocket<MaybeTlsStream<TcpStream>>, d: Duration) {
    let sock = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => s.get_ref(),
        _ => return,
    };
    let _ = sock.set_read_timeout(Some(d));
}

fn read_json(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Result<Option<Value>, String> {
    match ws.read() {
        // The server sends its JSON in binary frames as often as text ones.
        Ok(Message::Text(t)) => Ok(serde_json::from_str(t.as_str()).ok()),
        Ok(Message::Binary(b)) => Ok(serde_json::from_slice(&b).ok()),
        Ok(Message::Close(f)) => Err(format!("closed by server: {f:?}")),
        Ok(_) => Ok(None),
        Err(tungstenite::Error::Io(e))
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.to_string()),
    }
}

fn connect(key: &str, model: &str, mode: SubtitleMode) -> Result<Session, String> {
    let (mut ws, _) = tungstenite::connect(format!("{URL}?key={key}"))
        // The error text can carry the URL; never let the key reach a log.
        .map_err(|e| e.to_string().replace(key, "<key>"))?;
    ws.send(Message::text(setup_message(model, target_code(mode)).to_string()))
        .map_err(|e| e.to_string())?;

    // Wait for setupComplete before sending audio.
    set_read_timeout(&ws, Duration::from_secs(10));
    loop {
        match read_json(&mut ws)? {
            Some(v) if v.get("setupComplete").is_some() => break,
            Some(v) if v.get("error").is_some() => return Err(v["error"].to_string()),
            Some(_) => {}
            None => return Err("no setupComplete within 10 s".into()),
        }
    }
    set_read_timeout(&ws, Duration::from_millis(5));
    Ok(Session { ws, mode, last_sent: Instant::now(), going_away: false })
}

// ── the worker ──────────────────────────────────────────────────────────────

fn emit(app: &AppHandle, mode: SubtitleMode, line: &Line) {
    let src_lang = if line.src_lang.is_empty() { "en" } else { line.src_lang.as_str() };
    let target = mode.target_lang();
    let mut subtitles = SubtitleTexts::default();
    let put = |slot: &str, text: String, s: &mut SubtitleTexts| match slot {
        "ko" => s.ko = Some(text),
        "zh" => s.zh = Some(text),
        _ => s.en = Some(text),
    };
    if !line.src.is_empty() {
        put(src_lang, line.src.clone(), &mut subtitles);
    }
    // Same-language audio gets no translation (echoTargetLanguage is off), so
    // the source line is the subtitle.
    if !target.is_empty() && target != src_lang && !line.dst.is_empty() {
        put(target, line.dst.clone(), &mut subtitles);
    }
    let _ = app.emit(
        "subtitle_update",
        SubtitleUpdate {
            id: format!("gem_{}", line.id),
            source_lang: src_lang.to_string(),
            source_text: line.src.clone(),
            mode,
            subtitles,
            is_final: line.is_final,
            started_at_ms: Some(line.started_ms),
            ended_at_ms: Some(line.ended_ms),
        },
    );
}

fn set_status(app: &AppHandle, status: &str) {
    let status = status.to_string();
    state::update_and_emit(app, move |s| {
        s.asr_status = status.clone();
        s.translation_status = status;
    });
}

/// Consume 16 kHz mono f32 from the capture thread and stream it to Gemini.
/// Exits when `stop` is set or the capture side hangs up.
pub fn start_gemini_worker(rx: Receiver<Vec<f32>>, app: AppHandle, stop: Arc<AtomicBool>, key: String) {
    let model = std::env::var("GEMINI_LIVE_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    std::thread::Builder::new()
        .name("gemini-live".into())
        .spawn(move || {
            log::info!("gemini-live: worker started (model {model})");
            let mut session: Option<Session> = None;
            let mut seg = Segmenter::default();
            let mut pcm: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES * 4);
            let mut samples_in: u64 = 0;
            let mut last_fail: Option<Instant> = None;
            let mut last_mode = state::read_state(&app, |s| s.mode).unwrap_or_default();
            // Session-relative ms, from the audio clock so it matches the ASR path.
            let now_ms = |n: u64| n / 16;

            while !stop.load(Ordering::Relaxed) {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(chunk) => {
                        samples_in += chunk.len() as u64;
                        pcm.extend(chunk.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16));
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }

                // A mode change needs a new session: the target is fixed at setup.
                let mode = state::read_state(&app, |s| s.mode).unwrap_or_default();
                if mode != last_mode {
                    if let Some(l) = seg.flush(now_ms(samples_in)) {
                        emit(&app, last_mode, &l);
                    }
                    last_mode = mode;
                }
                if session.as_ref().is_some_and(|s| s.mode != mode || s.going_away) {
                    log::info!("gemini-live: reopening session");
                    if let Some(mut s) = session.take() {
                        let _ = s.ws.close(None);
                    }
                }

                // Send every whole frame; connect lazily, only when there is audio.
                while pcm.len() >= FRAME_SAMPLES {
                    if session.is_none() {
                        if last_fail.is_some_and(|t| t.elapsed() < RETRY_AFTER) {
                            pcm.clear(); // audio from before the outage is stale
                            break;
                        }
                        set_status(&app, "loading");
                        match connect(&key, &model, mode) {
                            Ok(s) => {
                                log::info!("gemini-live: session open (target {})", target_code(mode));
                                set_status(&app, "ready");
                                last_fail = None;
                                session = Some(s);
                            }
                            Err(e) => {
                                log::error!("gemini-live: connect failed: {e}");
                                set_status(&app, "error");
                                last_fail = Some(Instant::now());
                                pcm.clear();
                                break;
                            }
                        }
                    }
                    let s = session.as_mut().expect("connected above");
                    let frame: Vec<i16> = pcm.drain(..FRAME_SAMPLES).collect();
                    if let Err(e) = s.ws.send(Message::text(audio_message(&frame))) {
                        log::warn!("gemini-live: send failed, will reconnect: {e}");
                        session = None;
                        break;
                    }
                    s.last_sent = Instant::now();
                }

                // Drain whatever the server has sent.
                if let Some(s) = session.as_mut() {
                    loop {
                        match read_json(&mut s.ws) {
                            Ok(Some(v)) => {
                                let p = parse(&v);
                                if p.go_away {
                                    log::info!("gemini-live: goAway, rotating session");
                                    s.going_away = true;
                                }
                                if let Some(l) = seg.feed(p.src, p.dst, now_ms(samples_in)) {
                                    emit(&app, mode, &l);
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                log::warn!("gemini-live: session ended: {e}");
                                session = None;
                                break;
                            }
                        }
                    }
                }
                if let Some(l) = seg.tick(now_ms(samples_in)) {
                    emit(&app, mode, &l);
                }

                // Nothing playing: close before the server's 120 s idle cutoff.
                if session.as_ref().is_some_and(|s| s.last_sent.elapsed() > IDLE_CLOSE) {
                    log::info!("gemini-live: idle, closing session until audio returns");
                    if let Some(mut s) = session.take() {
                        let _ = s.ws.close(None);
                    }
                }
            }

            if let Some(l) = seg.flush(now_ms(samples_in)) {
                emit(&app, last_mode, &l);
            }
            if let Some(mut s) = session.take() {
                let _ = s.ws.close(None);
            }
            log::info!("gemini-live: worker exited");
        })
        .expect("spawn gemini-live thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(seg: &mut Segmenter, src: &str, dst: &str, t: u64) -> Option<Line> {
        seg.feed(Some((src, Some("ko"))), Some(dst), t)
    }

    #[test]
    fn deltas_accumulate_into_one_line() {
        let mut seg = Segmenter::default();
        let l = feed(&mut seg, "이거", "這個", 1000).unwrap();
        assert!(!l.is_final);
        let l = feed(&mut seg, " 뭐야?", "是什麼？", 2000).unwrap();
        assert!(l.is_final);
        assert_eq!(l.src, "이거 뭐야?");
        assert_eq!(l.dst, "這個是什麼？");
        assert_eq!(l.src_lang, "ko");
    }

    #[test]
    fn source_after_its_sentence_end_carries_to_the_next_line() {
        // Measured: the source runs ahead of the translation.
        let mut seg = Segmenter::default();
        feed(&mut seg, " 선글라스 무조건", "那副太陽眼鏡", 7000);
        let l = feed(&mut seg, " 깨야 되거든. 동대문", "一定要戴。", 8000).unwrap();
        assert!(l.is_final);
        assert_eq!(l.src, "선글라스 무조건 깨야 되거든.");
        let next = feed(&mut seg, " 아니 노래", "東大門，", 9000).unwrap();
        assert_eq!(next.id, l.id + 1);
        assert_eq!(next.src, "동대문 아니 노래");
        assert!(!next.is_final);
    }

    #[test]
    fn empty_deltas_are_not_changes() {
        let mut seg = Segmenter::default();
        assert_eq!(feed(&mut seg, "", "", 1000), None);
    }

    #[test]
    fn quiet_closes_an_unpunctuated_line() {
        let mut seg = Segmenter::default();
        feed(&mut seg, " 하트", "愛心", 1000);
        assert_eq!(seg.tick(2000), None);
        let l = seg.tick(2600).unwrap();
        assert!(l.is_final);
        assert_eq!(seg.tick(5000), None, "nothing left to close");
    }

    #[test]
    fn same_language_source_closes_on_quiet() {
        // No translation arrives for audio already in the target language.
        let mut seg = Segmenter::default();
        seg.feed(Some(("Hello there.", Some("en-US"))), None, 1000).unwrap();
        let l = seg.tick(3000).unwrap();
        assert_eq!((l.src.as_str(), l.dst.as_str(), l.src_lang.as_str()), ("Hello there.", "", "en"));
    }

    #[test]
    fn long_runs_are_cut() {
        let mut seg = Segmenter::default();
        feed(&mut seg, "가", "一", 0);
        let l = feed(&mut seg, "나", "二", MAX_LINE_MS).unwrap();
        assert!(l.is_final);
    }

    #[test]
    fn languages_fold_onto_overlay_slots() {
        assert_eq!(fold_lang("ko-KR"), "ko");
        assert_eq!(fold_lang("cmn-Hant-TW"), "zh");
        assert_eq!(fold_lang("zh-Hans"), "zh");
        assert_eq!(fold_lang("ja"), "en");
    }

    #[test]
    fn targets_and_setup() {
        assert_eq!(target_code(SubtitleMode::Zh), "zh-Hant");
        assert_eq!(target_code(SubtitleMode::ZhHans), "zh-Hans");
        let s = setup_message("m", "ko");
        assert_eq!(s["setup"]["model"], "models/m");
        assert_eq!(s["setup"]["generationConfig"]["translationConfig"]["targetLanguageCode"], "ko");
    }

    #[test]
    fn parses_transcripts_and_go_away() {
        let v = json!({"serverContent": {
            "inputTranscription": {"text": " 뭐야?", "languageCode": "ko"},
            "outputTranscription": {"text": "是什麼？", "languageCode": "zh-Hant"},
        }});
        let p = parse(&v);
        assert_eq!(p.src, Some((" 뭐야?", Some("ko"))));
        assert_eq!(p.dst, Some("是什麼？"));
        assert!(!p.go_away);
        assert!(parse(&json!({"goAway": {"timeLeft": "50s"}})).go_away);
    }

    #[test]
    fn audio_frames_are_little_endian_pcm() {
        let m: Value = serde_json::from_str(&audio_message(&[1, -1])).unwrap();
        let data = m["realtimeInput"]["audio"]["data"].as_str().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(data).unwrap();
        assert_eq!(bytes, vec![1, 0, 0xff, 0xff]);
    }

    /// Streams `bench/sample.wav` through a real session and prints the lines.
    /// Needs network and a key; sends audio to Google.
    ///     cargo test --lib live_sample -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_sample() {
        crate::util::load_dotenv();
        let key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("TRANSLATE_AISTUDIO_API_KEY"))
            .expect("key");
        let wav = std::fs::read("../bench/sample.wav").unwrap();
        let pcm: Vec<i16> = wav[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let mut s = connect(&key, DEFAULT_MODEL, SubtitleMode::Zh).unwrap();
        let mut seg = Segmenter::default();
        let t0 = Instant::now();
        let mut finals = 0;
        for (i, frame) in pcm.chunks(FRAME_SAMPLES).take(300).enumerate() {
            s.ws.send(Message::text(audio_message(frame))).unwrap();
            let due = t0 + Duration::from_millis(100 * (i as u64 + 1));
            while Instant::now() < due {
                if let Some(v) = read_json(&mut s.ws).unwrap() {
                    let p = parse(&v);
                    let t = t0.elapsed().as_millis() as u64;
                    if let Some(l) = seg.feed(p.src, p.dst, t).or_else(|| seg.tick(t)) {
                        if l.is_final {
                            finals += 1;
                            println!("{:>6}ms #{} [{}] {} | {}", t, l.id, l.src_lang, l.src, l.dst);
                        }
                    }
                }
            }
        }
        assert!(finals >= 3, "expected several finished lines, got {finals}");
    }
}
