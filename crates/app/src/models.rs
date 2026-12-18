//! The model manager (P11).
//!
//! Until now a model was whatever `just model` had left in `.scratch/models`,
//! which is fine for the machine this was written on and useless everywhere
//! else: a fresh install finds nothing, says "no model", and the only way out
//! is a terminal and a URL. This module is what replaces that — a curated list
//! of models the app knows how to fetch, a download that survives being
//! interrupted, and a checksum that decides whether what arrived is what was
//! asked for.
//!
//! Three things are worth knowing before reading on.
//!
//! **The checksum is not a formality.** These files are 60–600 MB fetched over
//! a network the app does not control, and a truncated or tampered `.bin` does
//! not announce itself: whisper.cpp either refuses to load it with a message
//! about magic numbers, or — worse — loads it and transcribes noise. Verifying
//! before the file is put in place is what turns that into one clear sentence.
//! The published SHA256 of each file is baked in below; a mismatch deletes the
//! download rather than keeping it.
//!
//! **Downloads resume.** 600 MB on a venue's network is not a reliable
//! proposition, and restarting from zero after each failure is how somebody
//! gives up. The partial file is kept as `<name>.bin.part` and continued with a
//! range request; only a complete, verified file is renamed into place, so the
//! directory never holds a `.bin` that is not a whole model.
//!
//! **Nothing here is required.** The catalogue is a convenience, not a gate: an
//! operator on a machine that will never see the internet can select the custom
//! model and point the app at a `.bin` they carried in on a stick, and the
//! development search in [`crate::worker`] still works. See [`resolve`] for the
//! order those are tried in.

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// What a model is for.
///
/// The two are not interchangeable and live in the same directory with the
/// same extension, so the distinction is carried explicitly rather than
/// guessed from the file name the way [`crate::worker`] has to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts")]
pub enum ModelKind {
    /// Transcribes. Handed to whisper.cpp as `--model`.
    Speech,
    /// Decides whether a stretch of audio is speech at all. Without it whisper
    /// transcribes noise and silence, and invents sentences for both.
    Vad,
}

/// Which recogniser a speech model is for.
///
/// Decided by the files rather than by a setting: the sidecar runs whisper
/// when `--model` is a file, Qwen3-ASR when it is a directory holding a
/// `config.json`, and Parakeet for any other directory. Reported to the UI
/// because they do not take the same input — neither Parakeet nor Qwen3-ASR
/// reads a prompt, so the vocabulary does nothing while they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts", rename = "SpeechEngine")]
pub enum Engine {
    /// whisper.cpp, one `ggml-*.bin`. Reads the vocabulary prompt.
    Whisper,
    /// NVIDIA Parakeet TDT through sherpa-onnx: a directory of ONNX files.
    /// Ignores the vocabulary and the stream's language.
    Parakeet,
    /// Alibaba Qwen3-ASR on Metal: a directory with the official release's
    /// safetensors weights. Honours the stream's language, ignores the
    /// vocabulary. macOS only — see [`Entry::offered`].
    Qwen,
}

/// One model the app knows how to fetch.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Stable identifier, also the installed name — `ggml-{id}.bin`, or the
    /// directory `{id}` for a model of several files. This is what a profile
    /// stores, so it must not change once shipped.
    pub id: &'static str,
    pub kind: ModelKind,
    /// Shown in the picker.
    pub label: &'static str,
    /// One line on when to choose this one. The operator picking a model is an
    /// audio engineer, not somebody who knows what a quantised tensor is.
    pub note: &'static str,
    /// What is downloaded. One file for whisper and the VAD; several for
    /// Parakeet, which installs as a directory — see [`installed_path`].
    pub files: &'static [File],
}

/// One file of a catalogue entry.
#[derive(Debug, Clone, Copy)]
pub struct File {
    /// The name inside the model's directory. Unused for a single-file entry,
    /// which installs as `ggml-{id}.bin` whatever the host calls it.
    pub name: &'static str,
    pub url: &'static str,
    /// SHA256 of the finished file, as the host publishes it.
    pub sha256: &'static str,
    /// Expected size. Used for the progress bar before the first byte arrives
    /// and as the cheap check that runs before the expensive one.
    pub bytes: u64,
}

impl Entry {
    /// Everything that is downloaded, in bytes.
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes).sum()
    }

    /// A directory of files rather than one `.bin`.
    pub fn is_bundle(&self) -> bool {
        self.files.len() > 1
    }

    pub fn engine(&self) -> Option<Engine> {
        match self.kind {
            ModelKind::Speech if self.files.iter().any(|f| f.name == QWEN_MARKER) => {
                Some(Engine::Qwen)
            }
            ModelKind::Speech if self.is_bundle() => Some(Engine::Parakeet),
            ModelKind::Speech => Some(Engine::Whisper),
            ModelKind::Vad => None,
        }
    }

    /// Whether this build offers the model at all. Qwen3-ASR runs on Metal
    /// and nowhere else in this app, so off macOS it is neither listed nor
    /// downloadable — 2–5 GB for a model the sidecar would refuse to load.
    pub fn offered(&self) -> bool {
        self.engine() != Some(Engine::Qwen) || cfg!(target_os = "macos")
    }
}

/// The file whose presence in a model directory means Qwen3-ASR. The sidecar
/// tests for the same name.
const QWEN_MARKER: &str = "config.json";

/// The Hugging Face URL of one file of the official Qwen3-ASR release, pinned
/// to a revision so the checksums cannot be moved under it.
macro_rules! qwen_url {
    ($size:literal, $rev:literal, $file:literal) => {
        concat!(
            "https://huggingface.co/Qwen/Qwen3-ASR-",
            $size,
            "/resolve/",
            $rev,
            "/",
            $file
        )
    };
}

/// The models the app offers to download.
///
/// Deliberately short. A picker with thirty entries is a research project, and
/// the question an engineer actually has is "faster or better?" — so there is
/// one recommendation, one step down and one step up — and Parakeet and
/// Qwen3-ASR beside them, the other engines, for houses where their speed or
/// accuracy is worth more than the vocabulary.
///
/// Qwen3-ASR is the official release as Alibaba publishes it, in bf16: the
/// sidecar builds the one file it lacks (`tokenizer.json`) on first load. Its
/// two sizes share the tokenizer files, which are listed for each because a
/// model directory has to be whole on its own.
///
/// Sizes and checksums are the ones published for these files; see
/// [`File::sha256`] for what they are for.
pub const CATALOGUE: &[Entry] = &[
    Entry {
        id: "base-q5_1",
        kind: ModelKind::Speech,
        label: "Base (quantised)",
        note: "Fastest, for weak machines.",
        files: &[File {
            name: "",
            url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin",
            sha256: "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
            bytes: 59_707_625,
        }],
    },
    Entry {
        id: "small-q5_1",
        kind: ModelKind::Speech,
        label: "Small (quantised)",
        note: "Fast and accurate; handles German and English mixed.",
        files: &[File {
            name: "",
            url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin",
            sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
            bytes: 190_085_487,
        }],
    },
    Entry {
        id: "large-v3-turbo-q5_0",
        kind: ModelKind::Speech,
        label: "Large v3 turbo (quantised)",
        note: "Most accurate, and slower.",
        files: &[File {
            name: "",
            url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
            sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
            bytes: 574_041_195,
        }],
    },
    Entry {
        id: "parakeet-tdt-0.6b-v3-int8",
        kind: ModelKind::Speech,
        label: "Parakeet TDT v3 (NVIDIA)",
        note: "Fast and accurate, picks the language itself. Ignores the vocabulary.",
        // Pinned to one revision of the export, so the checksums cannot be
        // moved under it.
        files: &[
            File {
                name: "encoder.int8.onnx",
                url: "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/resolve/2bda32ec70b097a55adaa07d9a7173915b43cc78/encoder.int8.onnx",
                sha256: "acfc2b4456377e15d04f0243af540b7fe7c992f8d898d751cf134c3a55fd2247",
                bytes: 652_184_281,
            },
            File {
                name: "decoder.int8.onnx",
                url: "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/resolve/2bda32ec70b097a55adaa07d9a7173915b43cc78/decoder.int8.onnx",
                sha256: "179e50c43d1a9de79c8a24149a2f9bac6eb5981823f2a2ed88d655b24248db4e",
                bytes: 11_845_275,
            },
            File {
                name: "joiner.int8.onnx",
                url: "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/resolve/2bda32ec70b097a55adaa07d9a7173915b43cc78/joiner.int8.onnx",
                sha256: "3164c13fc2821009440d20fcb5fdc78bff28b4db2f8d0f0b329101719c0948b3",
                bytes: 6_355_277,
            },
            File {
                name: "tokens.txt",
                url: "https://huggingface.co/csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/resolve/2bda32ec70b097a55adaa07d9a7173915b43cc78/tokens.txt",
                sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
                bytes: 93_939,
            },
        ],
    },
    Entry {
        id: "qwen3-asr-0.6b",
        kind: ModelKind::Speech,
        label: "Qwen3-ASR 0.6B (Alibaba)",
        note: "Fast, follows the channel's language. Ignores the vocabulary. Mac only.",
        files: &[
            File {
                name: "config.json",
                url: qwen_url!("0.6B", "5eb144179a02acc5e5ba31e748d22b0cf3e303b0", "config.json"),
                sha256: "76d3ae4601ce939830b2517f4a6cadb86cc51316c3900af6b020b051c21a478c",
                bytes: 6_193,
            },
            File {
                name: "model.safetensors",
                url: qwen_url!("0.6B", "5eb144179a02acc5e5ba31e748d22b0cf3e303b0", "model.safetensors"),
                sha256: "79d6cbd4c98c7bbffe9db2edac07f56cd6637d0d5944b27f6c2b8353840323ea",
                bytes: 1_876_091_704,
            },
            File {
                name: "vocab.json",
                url: qwen_url!("0.6B", "5eb144179a02acc5e5ba31e748d22b0cf3e303b0", "vocab.json"),
                sha256: "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
                bytes: 2_776_833,
            },
            File {
                name: "merges.txt",
                url: qwen_url!("0.6B", "5eb144179a02acc5e5ba31e748d22b0cf3e303b0", "merges.txt"),
                sha256: "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5",
                bytes: 1_671_853,
            },
            File {
                name: "tokenizer_config.json",
                url: qwen_url!("0.6B", "5eb144179a02acc5e5ba31e748d22b0cf3e303b0", "tokenizer_config.json"),
                sha256: "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c",
                bytes: 12_487,
            },
        ],
    },
    Entry {
        id: "qwen3-asr-1.7b",
        kind: ModelKind::Speech,
        label: "Qwen3-ASR 1.7B (Alibaba)",
        note: "Most accurate on noisy channels; needs a lot of memory. Ignores the vocabulary. Mac only.",
        files: &[
            File {
                name: "config.json",
                url: qwen_url!("1.7B", "7278e1e70fe206f11671096ffdd38061171dd6e5", "config.json"),
                sha256: "2e74a751548b8ad7d7526d29365ad8144c345d8b412b1152d25dc6698452712f",
                bytes: 6_194,
            },
            File {
                name: "model.safetensors.index.json",
                url: qwen_url!("1.7B", "7278e1e70fe206f11671096ffdd38061171dd6e5", "model.safetensors.index.json"),
                sha256: "f994739fe38e5210b9e3e8ce6c6307315e2ceac3cb630e7b7414d69dce520f60",
                bytes: 64_821,
            },
            File {
                name: "model-00001-of-00002.safetensors",
                url: qwen_url!("1.7B", "7278e1e70fe206f11671096ffdd38061171dd6e5", "model-00001-of-00002.safetensors"),
                sha256: "a4cd1f1a04d90b757dc7f7dd26254e69a013b19e80efe590a83c6a3bde8608d6",
                bytes: 4_220_320_824,
            },
            File {
                name: "model-00002-of-00002.safetensors",
                url: qwen_url!("1.7B", "7278e1e70fe206f11671096ffdd38061171dd6e5", "model-00002-of-00002.safetensors"),
                sha256: "6e0b9d9e09e2e0238e7ef3cc8a484ab387e91b90f1900bedf88bc92d7929ccfc",
                bytes: 478_200_688,
            },
            File {
                name: "vocab.json",
                url: qwen_url!("1.7B", "7278e1e70fe206f11671096ffdd38061171dd6e5", "vocab.json"),
                sha256: "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
                bytes: 2_776_833,
            },
            File {
                name: "merges.txt",
                url: qwen_url!("1.7B", "7278e1e70fe206f11671096ffdd38061171dd6e5", "merges.txt"),
                sha256: "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5",
                bytes: 1_671_853,
            },
            File {
                name: "tokenizer_config.json",
                url: qwen_url!("1.7B", "7278e1e70fe206f11671096ffdd38061171dd6e5", "tokenizer_config.json"),
                sha256: "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c",
                bytes: 12_487,
            },
        ],
    },
    Entry {
        id: "silero-v5.1.2",
        kind: ModelKind::Vad,
        label: "Silero VAD v5.1.2",
        note: "Required for good results.",
        files: &[File {
            name: "",
            url: "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin",
            sha256: "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf",
            bytes: 885_098,
        }],
    },
];

/// What a machine with nothing configured should end up with.
///
/// "Latency first" is the project's stated priority, and §8 of measurements.md
/// is this model — recommending anything else would mean every number in that
/// file describes a setup nobody runs.
pub const DEFAULT_SPEECH: &str = "small-q5_1";
pub const DEFAULT_VAD: &str = "silero-v5.1.2";

/// The id the custom model is selected by.
///
/// Not a catalogue entry: there is nothing to download, and the file it points
/// at is whatever the operator carried in. It lives in the same `model` field
/// as a catalogue id so that the picker has one answer rather than a choice
/// and an override that can disagree with it.
pub const CUSTOM: &str = "custom";

/// The models directory, inside the app's data directory.
pub const DIR_NAME: &str = "models";

pub fn entry(id: &str) -> Option<&'static Entry> {
    CATALOGUE.iter().find(|e| e.id == id)
}

/// The file a catalogue entry installs as.
///
/// The same `ggml-<id>.bin` convention `just model` uses, so a model downloaded
/// by hand into the app's directory is simply found, and the two ways of
/// getting one do not produce two naming schemes.
pub fn file_name(id: &str) -> String {
    format!("ggml-{id}.bin")
}

/// Where a model is installed: `ggml-{id}.bin`, or the directory `{id}` for
/// one of several files. The directory is what the sidecar is handed, and its
/// being a directory is how it knows to run Parakeet.
pub fn installed_path(dir: &Path, id: &str) -> PathBuf {
    match entry(id) {
        Some(entry) if entry.is_bundle() => dir.join(id),
        _ => dir.join(file_name(id)),
    }
}

/// Where an interrupted download waits to be continued: `<name>.part` beside
/// the model, a file or a directory as the model is.
fn part_path(dir: &Path, id: &str) -> PathBuf {
    let installed = installed_path(dir, id);
    let mut name = installed.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    installed.with_file_name(name)
}

/// Bytes waiting in a part file, or in all the files of a part directory.
fn part_bytes(path: &Path) -> u64 {
    if path.is_dir() {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    } else {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }
}

/// Whether a path holds a model the sidecar can be handed — a `.bin`, or a
/// Parakeet directory. Only installed bundles are directories, and they
/// appear in one rename, so a directory that exists is a whole one.
fn is_model(path: &Path) -> bool {
    path.is_file() || path.is_dir()
}

/// Which engine the sidecar will run for a model path. Mirrors the sidecar's
/// own test, so the UI is told what actually happens.
pub fn engine_of(path: &Path) -> Engine {
    if path.is_dir() && path.join(QWEN_MARKER).is_file() {
        Engine::Qwen
    } else if path.is_dir() {
        Engine::Parakeet
    } else {
        Engine::Whisper
    }
}

/// Which models the operator chose. The slice of [`crate::config::Config`]
/// this module cares about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// Catalogue id of the speech model, or [`CUSTOM`] for the one `path`
    /// points at.
    pub speech: Option<String>,
    /// Catalogue id of the VAD model.
    pub vad: Option<String>,
    /// The `.bin` the custom model points at, for a machine that cannot reach
    /// the internet at all. Only used when `speech` is [`CUSTOM`]: the path is
    /// remembered while another model is selected, the way a catalogue model
    /// stays downloaded while it is not the one running.
    pub path: Option<String>,
}

/// The models a session will actually run with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub speech: PathBuf,
    /// `None` degrades the result, it does not prevent a session — see
    /// [`crate::worker::Worker::spawn`].
    pub vad: Option<PathBuf>,
    /// Where the speech model came from, for the log and for the UI. Without
    /// it "no model" and "a model you did not mean" look identical.
    pub source: Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts", rename = "ModelSource")]
pub enum Source {
    /// Downloaded by the model manager into the app's own directory.
    Managed,
    /// The custom model: a path the operator typed. The offline way in.
    Custom,
    /// `FLUESTR_MODEL`. Developer escape hatch, and it outranks
    /// everything so that a test run is never at the mercy of whatever the
    /// developer last clicked in the UI.
    Environment,
    /// Left by `just model` in `.scratch/models`. Development only.
    Development,
}

/// Works out which model files a session should use.
///
/// The order is the point, so it is spelled out rather than left to the reader
/// of the `if` chain:
///
/// 1. `FLUESTR_MODEL` — a test that sets it must get it, whatever is
///    configured.
/// 2. The custom model's path, if the custom model is the one selected.
/// 3. The selected catalogue model, if it is installed.
/// 4. The default catalogue model, if it happens to be installed — a machine
///    that downloaded one and never opened the picker should still run.
/// 5. Whatever `just model` left in `.scratch/models`, so the development
///    workflow this replaces keeps working.
///
/// Falling off the end is the "no model" state, and it is an error with an
/// actionable sentence rather than a silent malfunction: the previous
/// behaviour, a session that starts and transcribes nothing, is the thing this
/// package exists to remove.
pub fn resolve(dir: &Path, selection: &Selection) -> Result<Resolved> {
    let vad = resolve_vad(dir, selection);

    if let Ok(path) = std::env::var("FLUESTR_MODEL") {
        let path = PathBuf::from(path);
        if !is_model(&path) {
            bail!("FLUESTR_MODEL points at {} — not a model", path.display());
        }
        return Ok(Resolved {
            speech: path,
            vad,
            source: Source::Environment,
        });
    }

    if selection.speech.as_deref() == Some(CUSTOM) {
        let path = selection
            .path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "the custom model is selected but no file is set — say where it is in Settings"
                )
            })?;
        let path = PathBuf::from(path);
        if !is_model(&path) {
            bail!(
                "the model file set in Settings is not there: {}",
                path.display()
            );
        }
        return Ok(Resolved {
            speech: path,
            vad,
            source: Source::Custom,
        });
    }

    for id in [selection.speech.as_deref(), Some(DEFAULT_SPEECH)]
        .into_iter()
        .flatten()
    {
        let path = installed_path(dir, id);
        if is_model(&path) {
            return Ok(Resolved {
                speech: path,
                vad,
                source: Source::Managed,
            });
        }
    }

    // A selected model that is not installed is worth its own sentence: it is
    // the state a half-finished download leaves behind, and "no model at all"
    // would send the operator looking in the wrong place.
    if let Some(id) = selection.speech.as_deref() {
        if entry(id).is_some() {
            bail!("the selected model '{id}' is not downloaded yet — install it in Settings");
        }
    }

    if let Ok(path) = crate::worker::find_model() {
        return Ok(Resolved {
            speech: path,
            vad,
            source: Source::Development,
        });
    }

    bail!("no speech model installed — download one on the Settings page")
}

/// The VAD half, which never fails: a missing one costs quality, not the
/// session, and the sidecar says so loudly enough on its own.
fn resolve_vad(dir: &Path, selection: &Selection) -> Option<PathBuf> {
    if let Ok(path) = std::env::var("FLUESTR_VAD_MODEL") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    for id in [selection.vad.as_deref(), Some(DEFAULT_VAD)]
        .into_iter()
        .flatten()
    {
        let path = installed_path(dir, id);
        if path.is_file() {
            return Some(path);
        }
    }

    crate::worker::find_vad_model()
}

/// How far a download has got. One of these goes to the UI per chunk, throttled
/// by the caller.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts", rename = "ModelProgress")]
pub struct Progress {
    pub id: String,
    /// Bytes on disk, resumed ones included — so a continued download picks up
    /// the bar where it left it rather than restarting at zero.
    pub received: u64,
    pub total: u64,
    pub stage: Stage,
    /// Set when `stage` is `failed`.
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts", rename = "DownloadStage")]
pub enum Stage {
    Downloading,
    /// Hashing 600 MB is not instant, and a progress bar that sits at 100 %
    /// while it happens looks like a hang.
    Verifying,
    Done,
    /// The partial file is kept; pressing download again continues it.
    Cancelled,
    Failed,
}

/// Downloads one catalogue entry into `dir`, resuming if a part file is there.
///
/// `report` is called as bytes arrive and again at each stage change. `cancel`
/// is checked between chunks: cancelling leaves the part file alone, because
/// the whole reason it exists is that this may take several attempts.
///
/// An entry of several files is fetched into a `.part` directory, each file
/// resumed and verified on its own, and the directory is renamed into place
/// once the last one checks out — so an installed bundle is always whole.
pub async fn download(
    entry: &'static Entry,
    dir: &Path,
    cancel: Arc<AtomicBool>,
    report: impl Fn(Progress),
) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating the model directory {}", dir.display()))?;

    let target = installed_path(dir, entry.id);
    let part = part_path(dir, entry.id);
    let total = entry.bytes();
    let done = |received| Progress {
        id: entry.id.into(),
        received,
        total,
        stage: Stage::Done,
        message: None,
    };

    let client = reqwest::Client::builder()
        .user_agent(concat!("fluestr/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building the HTTP client")?;

    if !entry.is_bundle() {
        let file = &entry.files[0];
        // Already there and already correct: nothing to do. Checked rather
        // than assumed, because "installed" is what the picker shows and a
        // file that was truncated after the fact should not keep claiming to
        // be a model.
        if target.is_file() && verify(&target, file.sha256)? {
            report(done(total));
            return Ok(target);
        }
        fetch(&client, entry, file, &part, &target, 0, &cancel, &report).await?;
        report(done(total));
        return Ok(target);
    }

    // A bundle is installed by one rename, so one that exists is whole.
    if target.is_dir() {
        report(done(total));
        return Ok(target);
    }
    std::fs::create_dir_all(&part).with_context(|| format!("creating {}", part.display()))?;
    let mut offset = 0;
    for file in entry.files {
        let path = part.join(file.name);
        // Finished on an earlier attempt: renamed into the staging directory
        // only once it had passed its checksum, so it is not fetched again.
        if !path.is_file() {
            let file_part = part.join(format!("{}.part", file.name));
            fetch(
                &client, entry, file, &file_part, &path, offset, &cancel, &report,
            )
            .await?;
        }
        offset += file.bytes;
    }
    std::fs::rename(&part, &target).with_context(|| format!("installing {}", target.display()))?;
    report(done(total));
    Ok(target)
}

/// Fetches one file into `part`, verifies it and renames it to `target`.
///
/// `offset` is what the entry's earlier files already account for, so the
/// progress bar runs across the whole entry rather than once per file.
#[allow(clippy::too_many_arguments)]
async fn fetch(
    client: &reqwest::Client,
    entry: &Entry,
    file: &File,
    part: &Path,
    target: &Path,
    offset: u64,
    cancel: &AtomicBool,
    report: &impl Fn(Progress),
) -> Result<()> {
    let total = entry.bytes();
    let progress = |received, stage| Progress {
        id: entry.id.into(),
        received: offset + received,
        total,
        stage,
        message: None,
    };

    let mut have = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    // A part file larger than the finished model is not a resume point, it is
    // debris from an interrupted write or a changed URL. Starting over is the
    // only thing a range request cannot recover from.
    if have >= file.bytes {
        let _ = std::fs::remove_file(part);
        have = 0;
    }

    let mut request = client.get(file.url);
    if have > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }

    let response = request
        .send()
        .await
        .with_context(|| format!("requesting {}", file.url))?;

    if !response.status().is_success() {
        bail!(
            "the download server answered {} for {}",
            response.status(),
            file.url
        );
    }

    // Asked to continue and got the whole file instead: the server does not do
    // ranges, so the part file is worthless and the write starts from the
    // front. Appending here would splice two copies together, and the checksum
    // would be the only thing that noticed — after the full download.
    let resumed = have > 0 && response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    if have > 0 && !resumed {
        tracing::info!(
            id = entry.id,
            "the server ignored the range request, starting over"
        );
        have = 0;
    }

    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(resumed)
        .truncate(!resumed)
        .open(part)
        .with_context(|| format!("opening {}", part.display()))?;

    let mut received = have;
    let mut stream = response.bytes_stream();
    // The bar moves in visible steps rather than on every chunk: eight bridge
    // events per second is plenty for a human, and a 600 MB file arrives in
    // tens of thousands of chunks.
    let mut last_reported = received;
    let step = (total / 200).max(256 * 1024);

    report(progress(received, Stage::Downloading));

    while let Some(chunk) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            // Deliberately without removing the part file.
            report(progress(received, Stage::Cancelled));
            bail!("cancelled");
        }

        let chunk = chunk.context("reading the download")?;
        use std::io::Write;
        out.write_all(&chunk)
            .with_context(|| format!("writing {}", part.display()))?;
        received += chunk.len() as u64;

        if received - last_reported >= step {
            last_reported = received;
            report(progress(received, Stage::Downloading));
        }
    }
    drop(out);

    report(progress(received, Stage::Verifying));

    // The cheap check first: a size that does not match cannot have the right
    // hash, and saying "truncated" is more useful than "checksum mismatch".
    let size = std::fs::metadata(part)?.len();
    if size != file.bytes {
        std::fs::remove_file(part).ok();
        bail!(
            "the download is {size} bytes, expected {} — it was cut short and has been discarded",
            file.bytes
        );
    }

    if !verify(part, file.sha256)? {
        // Removed, not kept: a file that fails its checksum must never be one
        // resume away from being installed, and keeping it is how a corrupt
        // model survives every later attempt.
        std::fs::remove_file(part).ok();
        bail!(
            "the downloaded file does not match its published checksum and has been discarded — \
             it is damaged or was tampered with"
        );
    }

    std::fs::rename(part, target).with_context(|| format!("installing {}", target.display()))
}

/// Hashes a file and compares it to a hex digest.
///
/// In one pass at the end rather than incrementally as chunks arrive, because
/// a resumed download would have to hash the part it did not fetch anyway —
/// and reading 600 MB back costs about a second against a download measured in
/// minutes.
pub fn verify(path: &Path, expected: &str) -> Result<bool> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("reading {} to check it", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).context("hashing the model")?;
    Ok(hex::encode(hasher.finalize()).eq_ignore_ascii_case(expected))
}

/// Removes an installed model, and any half-finished download of it.
pub fn remove(dir: &Path, id: &str) -> Result<()> {
    let entry = entry(id).ok_or_else(|| anyhow!("no such model: {id}"))?;
    let target = installed_path(dir, entry.id);
    let part = part_path(dir, entry.id);
    if entry.is_bundle() {
        if target.exists() {
            std::fs::remove_dir_all(&target)
                .with_context(|| format!("removing {}", target.display()))?;
        }
        let _ = std::fs::remove_dir_all(&part);
        return Ok(());
    }
    if target.exists() {
        std::fs::remove_file(&target).with_context(|| format!("removing {}", target.display()))?;
    }
    if part.exists() {
        let _ = std::fs::remove_file(&part);
    }
    Ok(())
}

/// One catalogue entry as the Settings page sees it.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts")]
pub struct ModelStatus {
    pub id: String,
    pub kind: ModelKind,
    pub label: String,
    pub note: String,
    /// `None` for the VAD, which is not a recogniser.
    pub engine: Option<Engine>,
    pub bytes: u64,
    pub installed: bool,
    /// Bytes of an interrupted download waiting to be continued. Shown so that
    /// "download" can honestly say "resume".
    pub partial: u64,
    pub recommended: bool,
}

/// The whole picker's state in one answer.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts")]
pub struct ModelsView {
    /// Shown on the page: an operator who has to put a file there by hand
    /// cannot be expected to know where macOS hides it.
    pub dir: String,
    pub models: Vec<ModelStatus>,
    /// The speech model a session would start with right now, and where it
    /// comes from. `None` is the "no model" state, with `problem` saying so.
    pub active: Option<String>,
    /// The recogniser `active` runs on. The vocabulary editor says it is
    /// ignored when this is Parakeet or Qwen3-ASR.
    pub engine: Option<Engine>,
    pub source: Option<Source>,
    pub problem: Option<String>,
    /// Whether speech detection would be running. A session without it works
    /// and transcribes noise, which is worth a warning rather than silence.
    pub vad: bool,
}

pub fn view(dir: &Path, selection: &Selection) -> ModelsView {
    let models = CATALOGUE
        .iter()
        .filter(|entry| entry.offered())
        .map(|entry| {
            let installed = is_model(&installed_path(dir, entry.id));
            ModelStatus {
                id: entry.id.into(),
                kind: entry.kind,
                label: entry.label.into(),
                note: entry.note.into(),
                engine: entry.engine(),
                bytes: entry.bytes(),
                installed,
                partial: if installed {
                    0
                } else {
                    part_bytes(&part_path(dir, entry.id))
                },
                recommended: entry.id == DEFAULT_SPEECH || entry.id == DEFAULT_VAD,
            }
        })
        .collect();

    match resolve(dir, selection) {
        Ok(resolved) => ModelsView {
            dir: dir.display().to_string(),
            models,
            active: Some(resolved.speech.display().to_string()),
            engine: Some(engine_of(&resolved.speech)),
            source: Some(resolved.source),
            problem: None,
            vad: resolved.vad.is_some(),
        },
        Err(err) => ModelsView {
            dir: dir.display().to_string(),
            models,
            active: None,
            engine: None,
            source: None,
            problem: Some(err.to_string()),
            vad: resolve_vad(dir, selection).is_some(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn temp_dir() -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fluestr-models-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("creating the test directory");
        dir
    }

    /// `FLUESTR_MODEL` outranks everything by design, which would make
    /// every resolution test below pass or fail depending on the developer's
    /// shell. The tests that are about the order below it say so by skipping.
    fn environment_is_clean() -> bool {
        std::env::var_os("FLUESTR_MODEL").is_none()
    }

    fn install(dir: &Path, id: &str) -> PathBuf {
        let path = installed_path(dir, id);
        std::fs::write(&path, b"not really a model").expect("writing the stand-in");
        path
    }

    #[test]
    fn every_catalogue_entry_has_a_usable_checksum() {
        // A typo here is not caught by anything else until a download fails
        // on a real machine, having spent ten minutes fetching the file.
        for (entry, file) in CATALOGUE
            .iter()
            .flat_map(|e| e.files.iter().map(move |f| (e, f)))
        {
            assert_eq!(
                file.sha256.len(),
                64,
                "{}: a SHA256 is 64 hex characters",
                entry.id
            );
            assert!(
                file.sha256.chars().all(|c| c.is_ascii_hexdigit()),
                "{}: not hex",
                entry.id
            );
            assert!(file.bytes > 0, "{}: no expected size", entry.id);
            assert!(
                file.url.starts_with("https://"),
                "{}: models are not fetched over plain HTTP",
                entry.id
            );
            // A bundle's files are named into its directory; an empty or
            // shared name would put two of them in one place.
            if entry.is_bundle() {
                assert!(!file.name.is_empty(), "{}: a file without a name", entry.id);
            }
        }
    }

    #[test]
    fn the_defaults_are_in_the_catalogue() {
        // They are what an unconfigured machine resolves to, so a rename that
        // misses one of them has to fail here rather than at someone's start.
        assert_eq!(
            entry(DEFAULT_SPEECH).map(|e| e.kind),
            Some(ModelKind::Speech)
        );
        assert_eq!(entry(DEFAULT_VAD).map(|e| e.kind), Some(ModelKind::Vad));
    }

    #[test]
    fn a_machine_with_nothing_installed_says_what_to_do() {
        // "Nothing installed" has to mean nothing the *development* search can
        // find either — on the machine this was written on `.scratch/models`
        // is full, and that fallback is deliberately allowed to reach outside
        // the empty directory this test creates.
        if !environment_is_clean() || crate::worker::find_model().is_ok() {
            return;
        }
        let dir = temp_dir();
        let view = view(&dir, &Selection::default());

        assert!(view.active.is_none());
        let problem = view.problem.expect("a machine without a model has one");
        assert!(
            problem.contains("Settings") || problem.contains("download"),
            "unactionable: {problem}"
        );
        // And the catalogue is still offered, because that is the way out.
        assert!(view.models.iter().any(|m| m.id == DEFAULT_SPEECH));
    }

    #[test]
    fn an_installed_default_is_found_without_being_selected() {
        if !environment_is_clean() {
            return;
        }
        let dir = temp_dir();
        let expected = install(&dir, DEFAULT_SPEECH);

        let resolved = resolve(&dir, &Selection::default()).expect("the installed default");
        assert_eq!(resolved.speech, expected);
        assert_eq!(resolved.source, Source::Managed);
    }

    #[test]
    fn the_custom_model_runs_when_it_is_the_one_selected() {
        if !environment_is_clean() {
            return;
        }
        // The way in without a network: somebody carried a model in on a stick,
        // said where it is and picked it in the list like any other.
        let dir = temp_dir();
        install(&dir, DEFAULT_SPEECH);
        let elsewhere = dir.join("carried-in.bin");
        std::fs::write(&elsewhere, b"not really a model").unwrap();

        let resolved = resolve(
            &dir,
            &Selection {
                speech: Some(CUSTOM.into()),
                vad: None,
                path: Some(elsewhere.display().to_string()),
            },
        )
        .expect("the custom model");

        assert_eq!(resolved.speech, elsewhere);
        assert_eq!(resolved.source, Source::Custom);
    }

    #[test]
    fn a_remembered_custom_path_does_not_override_the_selected_model() {
        if !environment_is_clean() {
            return;
        }
        // Switching back to a catalogue model must actually switch: the path
        // stays in the box the way a downloaded model stays on disk, and a
        // remembered path that silently won again is the bug this id replaces.
        let dir = temp_dir();
        let expected = install(&dir, DEFAULT_SPEECH);
        let elsewhere = dir.join("carried-in.bin");
        std::fs::write(&elsewhere, b"not really a model").unwrap();

        let resolved = resolve(
            &dir,
            &Selection {
                speech: Some(DEFAULT_SPEECH.into()),
                vad: None,
                path: Some(elsewhere.display().to_string()),
            },
        )
        .expect("the selected catalogue model");

        assert_eq!(resolved.speech, expected);
        assert_eq!(resolved.source, Source::Managed);
    }

    #[test]
    fn the_custom_model_without_a_path_says_what_is_missing() {
        if !environment_is_clean() {
            return;
        }
        let dir = temp_dir();
        install(&dir, DEFAULT_SPEECH);

        let err = resolve(
            &dir,
            &Selection {
                speech: Some(CUSTOM.into()),
                vad: None,
                path: None,
            },
        )
        .expect_err("a custom model with nothing to run");
        assert!(err.to_string().contains("no file is set"));
    }

    #[test]
    fn a_custom_path_that_is_not_there_is_an_error_not_a_fallback() {
        if !environment_is_clean() {
            return;
        }
        // Quietly falling back to the catalogue would mean an operator who
        // mistyped a path runs a different model than the one they chose and
        // is never told.
        let dir = temp_dir();
        install(&dir, DEFAULT_SPEECH);

        let err = resolve(
            &dir,
            &Selection {
                speech: Some(CUSTOM.into()),
                vad: None,
                path: Some("/nowhere/model.bin".into()),
            },
        )
        .expect_err("a path that is not there");
        assert!(err.to_string().contains("/nowhere/model.bin"));
    }

    #[test]
    fn a_selected_model_that_is_not_downloaded_says_exactly_that() {
        if !environment_is_clean() {
            return;
        }
        // The state a cancelled download leaves behind. "No model installed"
        // would send the operator looking for a problem they do not have.
        let dir = temp_dir();
        let err = resolve(
            &dir,
            &Selection {
                speech: Some("large-v3-turbo-q5_0".into()),
                vad: None,
                path: None,
            },
        )
        .expect_err("a selected model that is not there");
        assert!(
            err.to_string().contains("large-v3-turbo-q5_0"),
            "{err} does not name the model"
        );
    }

    #[test]
    fn the_vad_is_optional_and_the_speech_model_is_not() {
        if !environment_is_clean() {
            return;
        }
        let dir = temp_dir();
        install(&dir, DEFAULT_SPEECH);

        let resolved = resolve(&dir, &Selection::default()).expect("a speech model");
        // Whether a VAD is found depends on the developer's `.scratch`, so the
        // assertion is that the *speech* side did not depend on it.
        assert!(resolved.speech.is_file());

        install(&dir, DEFAULT_VAD);
        let with_vad = resolve(&dir, &Selection::default()).expect("still resolves");
        assert_eq!(with_vad.vad, Some(installed_path(&dir, DEFAULT_VAD)));
    }

    #[test]
    fn a_file_is_measured_against_its_checksum_not_its_name() {
        let dir = temp_dir();
        let path = dir.join("thing.bin");
        std::fs::write(&path, b"abc").unwrap();

        // SHA256("abc")
        let correct = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify(&path, correct).unwrap());
        assert!(verify(&path, &correct.to_uppercase()).unwrap());
        assert!(!verify(&path, &"0".repeat(64)).unwrap());

        // The case the check exists for: one byte different.
        std::fs::write(&path, b"abd").unwrap();
        assert!(!verify(&path, correct).unwrap());
    }

    #[test]
    fn removing_a_model_takes_its_half_download_with_it() {
        // Otherwise "remove and try again" leaves the failed attempt in place
        // and the retry resumes into exactly the state that was removed.
        let dir = temp_dir();
        install(&dir, DEFAULT_SPEECH);
        let part = part_path(&dir, DEFAULT_SPEECH);
        std::fs::write(&part, b"half").unwrap();

        remove(&dir, DEFAULT_SPEECH).expect("removing");

        assert!(!installed_path(&dir, DEFAULT_SPEECH).exists());
        assert!(!part.exists());
    }

    #[test]
    fn a_half_download_is_reported_so_the_button_can_say_resume() {
        let dir = temp_dir();
        std::fs::write(part_path(&dir, DEFAULT_SPEECH), vec![0u8; 4096]).unwrap();

        let view = view(&dir, &Selection::default());
        let status = view
            .models
            .iter()
            .find(|m| m.id == DEFAULT_SPEECH)
            .expect("the default is in the catalogue");
        assert!(!status.installed);
        assert_eq!(status.partial, 4096);
    }

    const PARAKEET: &str = "parakeet-tdt-0.6b-v3-int8";

    #[test]
    fn parakeet_installs_as_a_directory_and_runs_as_parakeet() {
        // The directory is the switch the sidecar reads, so the catalogue has
        // to put it there and the UI has to be told the same answer.
        let dir = temp_dir();
        assert_eq!(
            entry(PARAKEET).and_then(Entry::engine),
            Some(Engine::Parakeet)
        );
        assert_eq!(installed_path(&dir, PARAKEET), dir.join(PARAKEET));
        assert_eq!(
            part_path(&dir, PARAKEET),
            dir.join(format!("{PARAKEET}.part"))
        );
        assert_eq!(
            entry(DEFAULT_SPEECH).and_then(Entry::engine),
            Some(Engine::Whisper)
        );

        if !environment_is_clean() {
            return;
        }
        std::fs::create_dir_all(dir.join(PARAKEET)).unwrap();
        let view = view(
            &dir,
            &Selection {
                speech: Some(PARAKEET.into()),
                vad: None,
                path: None,
            },
        );
        assert_eq!(view.engine, Some(Engine::Parakeet));
        assert!(view.models.iter().any(|m| m.id == PARAKEET && m.installed));
    }

    #[test]
    fn qwen_installs_as_a_directory_and_runs_as_qwen() {
        // Both sizes are bundles like Parakeet's, told apart from it by the
        // `config.json` the sidecar tests for.
        let dir = temp_dir();
        for id in ["qwen3-asr-0.6b", "qwen3-asr-1.7b"] {
            assert_eq!(entry(id).and_then(Entry::engine), Some(Engine::Qwen));
            assert_eq!(installed_path(&dir, id), dir.join(id));
            assert_eq!(entry(id).unwrap().offered(), cfg!(target_os = "macos"));
        }
        assert!(entry(PARAKEET).unwrap().offered());

        let qwen = dir.join("qwen3-asr-0.6b");
        std::fs::create_dir_all(&qwen).unwrap();
        assert_eq!(
            engine_of(&qwen),
            Engine::Parakeet,
            "a directory without config.json"
        );
        std::fs::write(qwen.join(QWEN_MARKER), b"{}").unwrap();
        assert_eq!(engine_of(&qwen), Engine::Qwen);
    }

    #[test]
    fn a_half_downloaded_bundle_counts_every_file_and_is_removed_whole() {
        let dir = temp_dir();
        let part = part_path(&dir, PARAKEET);
        std::fs::create_dir_all(&part).unwrap();
        std::fs::write(part.join("tokens.txt"), vec![0u8; 100]).unwrap();
        std::fs::write(part.join("encoder.int8.onnx.part"), vec![0u8; 4000]).unwrap();

        let view = view(&dir, &Selection::default());
        let status = view.models.iter().find(|m| m.id == PARAKEET).unwrap();
        assert!(!status.installed);
        assert_eq!(status.partial, 4100);

        remove(&dir, PARAKEET).expect("removing");
        assert!(!part.exists());
    }
}
