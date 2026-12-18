//! The third engine: Alibaba's Qwen3-ASR (0.6B or 1.7B), run through the
//! `qwen3-asr` crate on candle's Metal backend.
//!
//! Selected by handing `--model` a directory that holds a `config.json` — the
//! official Hugging Face release as it is published (safetensors weights, the
//! BPE vocabulary and its configuration). See [`is_model_dir`].
//!
//! What it does and does not take, compared with whisper:
//!
//! - **No prompt.** Qwen3-ASR reads context from its system prompt, but
//!   handing it the vocabulary made it worse on intercom audio: on a stretch
//!   of music it answered with the vocabulary itself, and it bent ordinary
//!   words towards the listed ones ("noch ein Chorus" became "nochen
//!   Kommandos"). The vocabulary (P15) and the carried sentence (P25) are
//!   therefore dropped here, as for Parakeet.
//! - **A fixed language is honoured** — unlike Parakeet. The stream's language
//!   code is turned into the name the model was trained on; a language the
//!   model does not know falls back to its own detection.
//! - **No `no_speech` probability.** Reported as 0; the Silero gate in front
//!   of it is what keeps silence out.
//!
//! macOS only. Off macOS there is no GPU backend this crate can use without
//! CUDA, and on the CPU the 1.7B model is far too slow for an intercom; the
//! catalogue does not offer the models there, and a directory handed in by
//! hand is refused with a sentence rather than run at a crawl.

use anyhow::Result;
use std::path::Path;

/// The file that marks a Qwen3-ASR directory. Parakeet's export has none.
const CONFIG: &str = "config.json";

/// Whether `path` is a Qwen3-ASR model rather than a whisper `.bin` or a
/// Parakeet export.
pub fn is_model_dir(path: &Path) -> bool {
    path.is_dir() && path.join(CONFIG).is_file()
}

#[cfg(target_os = "macos")]
pub use imp::Qwen;

#[cfg(not(target_os = "macos"))]
pub struct Qwen;

#[cfg(not(target_os = "macos"))]
impl Qwen {
    pub fn load(dir: &Path) -> Result<Self> {
        anyhow::bail!(
            "{} is a Qwen3-ASR model, which this build runs only on macOS",
            dir.display()
        )
    }

    pub fn gpu(&self) -> bool {
        false
    }

    pub fn transcribe(
        &self,
        _pcm: &[f32],
        _language: Option<&str>,
    ) -> Result<(String, Option<String>, u32)> {
        unreachable!("never loaded off macOS")
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use anyhow::Context;
    use qwen3_asr::{AsrInference, TranscribeOptions};
    use std::time::Instant;

    /// The tokenizer file the crate loads. The official release does not ship
    /// it; it is built once from the files it does ship — see [`tokenizer`].
    const TOKENIZER: &str = "tokenizer.json";

    /// The shortest segment that is decoded: 100 ms at 16 kHz. Nothing that
    /// short holds a word, and the encoder's convolutions want a few frames.
    const MIN_SAMPLES: usize = 1_600;

    /// The most tokens one segment may produce. A six-second segment — the
    /// segmenter's ceiling — is a few dozen tokens of speech; this bounds the
    /// repetition loop a language model can fall into on noise, at a length
    /// no real segment reaches.
    const MAX_NEW_TOKENS: usize = 128;

    pub struct Qwen {
        engine: AsrInference,
        /// The languages the model was trained on, by the names its prompt
        /// uses ("German"). Read from its configuration rather than written
        /// down here, so a later release that adds some needs no change.
        languages: Vec<String>,
        gpu: bool,
    }

    impl Qwen {
        pub fn load(dir: &Path) -> Result<Self> {
            tokenizer::ensure(dir)?;
            let languages = supported_languages(dir)?;

            let (device, gpu) = match candle_core::Device::new_metal(0) {
                Ok(device) => (device, true),
                Err(err) => {
                    tracing::warn!(error = %err, "no Metal device: Qwen3-ASR runs on the CPU");
                    (candle_core::Device::Cpu, false)
                }
            };
            let engine = AsrInference::load(dir, device)
                .with_context(|| format!("loading the Qwen3-ASR model in {}", dir.display()))?;
            Ok(Self {
                engine,
                languages,
                gpu,
            })
        }

        pub fn gpu(&self) -> bool {
            self.gpu
        }

        /// Decodes one segment of 16 kHz mono in `language` (an ISO code such
        /// as `de`), or in whatever the model detects when that is `None`.
        /// Returns the text, the language the model reported as a code, and
        /// the time taken.
        pub fn transcribe(
            &self,
            pcm: &[f32],
            language: Option<&str>,
        ) -> Result<(String, Option<String>, u32)> {
            let t0 = Instant::now();
            if pcm.len() < MIN_SAMPLES {
                return Ok((String::new(), None, 0));
            }

            let name = language.and_then(|code| self.language_name(code));
            let mut options = TranscribeOptions::default().with_max_new_tokens(MAX_NEW_TOKENS);
            if let Some(name) = &name {
                options = options.with_language(name.clone());
            }
            let result = self
                .engine
                .transcribe_samples(pcm, options)
                .map_err(|e| anyhow::anyhow!("Qwen3-ASR: {e}"))?;

            let detected = match name {
                Some(_) => language.map(str::to_string),
                None => language_code(&result.language),
            };
            Ok((
                clean(&result.text),
                detected,
                t0.elapsed().as_millis() as u32,
            ))
        }

        /// The model's name for an ISO code, if it knows the language.
        ///
        /// whisper.cpp's table supplies the English name ("german"), which is
        /// what the model's prompt uses once capitalised. Where the two
        /// disagree — whisper calls `tl` Tagalog, the model says Filipino —
        /// the model is left to detect the language rather than be handed a
        /// name it was never trained on.
        fn language_name(&self, code: &str) -> Option<String> {
            let id = whisper_rs::get_lang_id(code)?;
            let full = whisper_rs::get_lang_str_full(id)?;
            self.languages
                .iter()
                .find(|l| l.eq_ignore_ascii_case(full))
                .cloned()
        }
    }

    /// The ISO code for a language name the model reported, via whisper's
    /// table. `None` for a name whisper does not know, or no speech at all.
    fn language_code(name: &str) -> Option<String> {
        let name = name.trim();
        (0..=whisper_rs::get_lang_max_id()).find_map(|id| {
            let full = whisper_rs::get_lang_str_full(id)?;
            full.eq_ignore_ascii_case(name)
                .then(|| whisper_rs::get_lang_str(id).map(str::to_string))
                .flatten()
        })
    }

    /// The text without the marker the model writes before it.
    ///
    /// With a fixed language the prompt ends on the language name, so the
    /// model opens its answer with `<asr_text>` — which the crate leaves in.
    fn clean(raw: &str) -> String {
        raw.replace("<asr_text>", "").trim().to_string()
    }

    fn supported_languages(dir: &Path) -> Result<Vec<String>> {
        let path = dir.join(CONFIG);
        let config: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?;
        Ok(config["support_languages"]
            .as_array()
            .map(|langs| {
                langs
                    .iter()
                    .filter_map(|l| l.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The `tokenizer.json` the official release lacks.
    mod tokenizer {
        use super::*;

        /// Writes `tokenizer.json` into the model directory unless it is
        /// already there. Built from `vocab.json`, `merges.txt` and
        /// `tokenizer_config.json`, which the release does ship.
        ///
        /// Written beside the model rather than kept in memory because the
        /// crate loads it from a path; a model directory the app downloaded
        /// is the app's own, so adding one file to it is harmless, and the
        /// next start finds it there.
        pub fn ensure(dir: &Path) -> Result<()> {
            let target = dir.join(TOKENIZER);
            if target.is_file() {
                return Ok(());
            }
            let read = |name: &str| {
                let path = dir.join(name);
                std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))
            };
            let json = build(
                &read("vocab.json")?,
                &read("merges.txt")?,
                &read("tokenizer_config.json")?,
            )?;
            // Through a temporary name, so an interrupted write never leaves a
            // half tokenizer that the next start would take as finished. The
            // name carries the process id because the pool starts its workers
            // together: two of them writing one part file would interleave,
            // while two renames of identical files onto one name are harmless.
            let part = dir.join(format!("{TOKENIZER}.{}.part", std::process::id()));
            std::fs::write(&part, json).with_context(|| format!("writing {}", part.display()))?;
            std::fs::rename(&part, &target)
                .with_context(|| format!("writing {}", target.display()))?;
            Ok(())
        }

        /// The Qwen2/Qwen3 byte-level BPE tokenizer in the `tokenizers`
        /// format. Adapted from the `qwen3-asr` crate's download path (MIT),
        /// which builds the same file but only when it downloads the model
        /// itself.
        fn build(vocab: &str, merges: &str, config: &str) -> Result<Vec<u8>> {
            let vocab: serde_json::Value =
                serde_json::from_str(vocab).context("parsing vocab.json")?;
            let merges: Vec<&str> = merges
                .lines()
                .filter(|l| !l.starts_with('#') && !l.is_empty())
                .collect();

            let config: serde_json::Value =
                serde_json::from_str(config).context("parsing tokenizer_config.json")?;
            let mut added: Vec<(u64, &serde_json::Value)> = config["added_tokens_decoder"]
                .as_object()
                .map(|map| {
                    map.iter()
                        .filter_map(|(k, v)| k.parse::<u64>().ok().map(|id| (id, v)))
                        .collect()
                })
                .unwrap_or_default();
            added.sort_by_key(|(id, _)| *id);
            let added: Vec<serde_json::Value> = added
                .into_iter()
                .map(|(id, v)| {
                    serde_json::json!({
                        "id": id,
                        "content": v["content"],
                        "single_word": false,
                        "lstrip": false,
                        "rstrip": false,
                        "normalized": false,
                        "special": v["special"],
                    })
                })
                .collect();

            let byte_level = serde_json::json!({
                "type": "ByteLevel",
                "add_prefix_space": false,
                "trim_offsets": false,
                "use_regex": false,
            });
            let json = serde_json::json!({
                "version": "1.0",
                "truncation": null,
                "padding": null,
                "added_tokens": added,
                "normalizer": {"type": "NFC"},
                "pre_tokenizer": {
                    "type": "Sequence",
                    "pretokenizers": [
                        {
                            "type": "Split",
                            "pattern": {"Regex": "(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\\r\\n\\p{L}\\p{N}]?\\p{L}+|\\p{N}| ?[^\\s\\p{L}\\p{N}]+[\\r\\n]*|\\s*[\\r\\n]+|\\s+(?!\\S)|\\s+"},
                            "behavior": "Isolated",
                            "invert": false,
                        },
                        byte_level,
                    ],
                },
                "post_processor": byte_level,
                "decoder": byte_level,
                "model": {
                    "type": "BPE",
                    "dropout": null,
                    "unk_token": null,
                    "continuing_subword_prefix": "",
                    "end_of_word_suffix": "",
                    "fuse_unk": false,
                    "byte_fallback": false,
                    "ignore_merges": false,
                    "vocab": vocab,
                    "merges": merges,
                },
            });
            Ok(serde_json::to_vec(&json)?)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_marker_is_cut_from_the_text() {
            assert_eq!(
                clean("<asr_text>Und noch ein Chorus."),
                "Und noch ein Chorus."
            );
            assert_eq!(clean("  und gleich Big End "), "und gleich Big End");
        }

        #[test]
        fn a_reported_language_name_maps_back_to_its_code() {
            assert_eq!(language_code("German").as_deref(), Some("de"));
            assert_eq!(language_code("english").as_deref(), Some("en"));
            assert_eq!(language_code("None"), None);
            assert_eq!(language_code(""), None);
        }
    }
}
