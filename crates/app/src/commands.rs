//! The one command layer (P16).
//!
//! Every mutation the app offers exists exactly once, here. The Tauri bridge
//! is a thin wrapper that hands a request to [`dispatch`]; the LAN remote's
//! socket hands it the same request. There is no second implementation to keep
//! in agreement, so the browser peer cannot quietly fall behind the desktop as
//! commands are added — a command that is not in [`Command`] is missing from
//! both views at once, which is the kind of gap that shows up immediately.
//!
//! What is deliberately *not* here is the handful of things the browser has no
//! equivalent for: the native file picker, the platform's attention request,
//! and the detached group windows. Those stay `#[tauri::command]`s in
//! [`crate::run`], because putting them here would mean an enum arm that
//! answers "not on this transport" — a shape that says the remote is missing
//! something, when what is true is that a browser tab is not a window.
//!
//! The arguments arrive in camelCase because that is what a frontend sends,
//! and the command names are snake_case because that is what they were called
//! when they were Tauri commands: this layer was extracted underneath a
//! working UI, and renaming the wire at the same time would have made the
//! extraction impossible to check.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tauri::{AppHandle, Manager, Runtime};

use crate::config::Config;
use crate::models;
use crate::remote;
use crate::rules::{CompiledRule, Rules};
use crate::session::{self, SessionConfig, SessionState, StreamUpdate};
use crate::{AppState, EVENT_CLEARED, EVENT_CONFIG, EVENT_MODEL_PROGRESS};

/// The model choice the Settings page is currently showing.
///
/// Sent with the request rather than read from the configuration file: the
/// page saves through a debounce, so the file answers with what was selected a
/// second ago, and the "in use" banner would contradict the radio button next
/// to it.
#[derive(Debug, Clone, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "models.ts", rename = "ModelSelection")]
pub struct SelectionArg {
    pub model: Option<String>,
    pub vad_model: Option<String>,
    pub model_path: Option<String>,
}

impl From<SelectionArg> for models::Selection {
    fn from(arg: SelectionArg) -> Self {
        Self {
            speech: arg.model,
            vad: arg.vad_model,
            path: arg.model_path,
        }
    }
}

/// Everything either transport can ask for.
///
/// Adjacently tagged, so a call is `{"command": "save_config", "args": {…}}`
/// and a command without arguments is `{"command": "stop_session"}` — the
/// content may be left out for a unit variant, which is what keeps the
/// no-argument calls from having to send an empty object.
#[derive(Debug, Deserialize)]
#[serde(
    tag = "command",
    content = "args",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Command {
    AppVersion,
    LoadConfig,
    SaveConfig {
        config: Config,
    },
    ListModels {
        selection: Option<SelectionArg>,
    },
    DownloadModel {
        id: String,
    },
    CancelDownload {
        id: String,
    },
    RemoveModel {
        id: String,
    },
    ListDevices,
    /// A WAV file as an input device (its channels and rate), for a profile
    /// that tests settings on a recording. Not for the remote: it would be a
    /// way to ask whether any file on this disk exists.
    ProbeAudioFile {
        path: String,
    },
    ListLanguages,
    /// The rules, already compiled by the view that holds the groups (P19).
    SetRules {
        rules: Vec<CompiledRule>,
    },
    SessionSnapshot,
    ClearCommunication,
    StartSession {
        config: SessionConfig,
    },
    StopSession,
    /// Renames a running channel, puts it onto another language, or trims its
    /// input, without stopping capture (P6).
    UpdateStreamConfig {
        update: StreamUpdate,
    },
    /// Moves the detection thresholds of a running session (P12).
    ///
    /// Beside `save_config` rather than part of it: the file is where the
    /// numbers live and the Settings page writes it on its own debounce, but a
    /// stored number that only takes effect at the next Start is no use to
    /// somebody setting it by ear while the room talks. Succeeds with nothing
    /// running — the file still has it, and the next session starts on it.
    UpdateTuning {
        tuning: crate::config::Tuning,
    },
    /// The vocabulary, pushed into the running session the way the tuning
    /// is. `None` or blank is no vocabulary.
    UpdateVocabulary {
        vocabulary: Option<String>,
    },
    /// Opens the device just to meter it, while no session is running (P8).
    ///
    /// Idempotent: asked for what is already being metered, it does nothing,
    /// which is what lets the Settings page ask on every edit without the
    /// bars stuttering.
    StartMonitor {
        config: SessionConfig,
    },
    StopMonitor,
    /// Trims one metered channel, as the knob is turned before a show.
    ///
    /// Separate from `update_stream_config` because it answers a different
    /// question — that one changes a *session*, and its answer is the session
    /// state, of which there is none here.
    SetMonitorGain {
        stream_id: u16,
        gain_db: i32,
    },
    /// The addresses the LAN remote could be served on (P16).
    ListInterfaces,
    /// Whether it is being served, and to how many browsers.
    RemoteStatus,
    /// How the outbound queue is doing (P19). Asked for once by every view as
    /// it opens, the way the chat snapshot is: the counters are cumulative and
    /// a window opened after a cue failed has to see that it did.
    WebhookStatus,
    /// Every output device, for the listen and shoutbox pickers (P22, P26).
    ListOutputDevices,
    /// Plays a bubble's audio on the machine's listen output, or into the
    /// shoutbox (P22). The app's own windows only: a browser plays in its own
    /// ears, through `replay_wav`.
    PlayReplay {
        segments: Vec<crate::replay::ClipKey>,
    },
    StopReplay,
    /// A bubble's audio as a WAV, for the LAN remote to play itself (P22).
    ReplayWav {
        segments: Vec<crate::replay::ClipKey>,
    },
    /// Where the line through the chat is, before which bubbles have lost
    /// their audio. Asked for once as a view opens.
    ReplayHorizon,
    /// What the shoutbox is doing, asked for once as a view opens (P26).
    ShoutboxStatus,
    /// The shoutbox's trim and mute, at once rather than after the save's
    /// debounce — a mute a second late is a second of talkback in the house.
    SetShoutboxLive {
        trim_db: i32,
        muted: bool,
    },
    /// Solos or releases one input onto the listen output — the host's
    /// headphones. Latching: other soloed inputs stay in.
    SetSolo {
        stream_id: u16,
        soloed: bool,
    },
    /// Which inputs are soloed, asked for once as a view opens.
    SoloStatus,
    /// The instances this one reads along with, and how each is doing (P29).
    SourcesStatus,
    /// Starts looking for other instances on the network, and answers with
    /// the ones found so far. More arrive as `servers-found`.
    DiscoverServers,
    /// Who answers at an address — for an instance added by hand. The app's
    /// own windows only: a browser on the LAN has no business making this
    /// machine knock on doors of its choosing.
    ProbeServer {
        address: String,
        port: u16,
    },
}

/// Who is asking.
///
/// One implementation of every command, but not one *trust*: a browser on the
/// LAN is a peer for running the show and not for what only the machine may
/// write — the remote's own settings, the custom model's path, and where a
/// webhook sends what was said (P19). The pages hide those from the remote;
/// this is what makes that true for a caller that is not one of the pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// One of the app's own windows.
    Window,
    /// A browser the LAN remote serves (P16).
    Remote,
}

/// Runs one command and answers with its result as JSON.
///
/// JSON rather than a typed result, because the two callers want different
/// things from it: the socket writes it to the wire, and the Tauri bridge
/// hands it back to a frontend that was going to parse JSON either way. A
/// typed answer would need an enum mirroring this one, which is the second
/// copy this module exists to avoid.
pub async fn dispatch<R: Runtime>(
    app: &AppHandle<R>,
    caller: Caller,
    command: Command,
) -> Result<Value, String> {
    let remote = caller == Caller::Remote;
    match command {
        Command::AppVersion => json(env!("CARGO_PKG_VERSION")),
        Command::LoadConfig => {
            let config = load_config(app)?;
            if remote {
                json(config.for_remote(&state(app)?.remote.secret()))
            } else {
                json(config)
            }
        }
        Command::SaveConfig { config } => json(save_config(app, caller, config).await?),
        Command::ListModels { selection } => {
            // The path is the machine's: a remote asking about a path of its
            // own choosing would be asking whether any file on this disk
            // exists, and the answer says.
            let selection = selection.map(|mut arg| {
                if remote {
                    arg.model_path = state(app).ok().and_then(|s| s.selection().path);
                }
                arg
            });
            json(list_models(app, selection)?)
        }
        Command::DownloadModel { id } => json(download_model(app, id).await?),
        Command::CancelDownload { id } => json(cancel_download(app, &id)?),
        Command::RemoveModel { id } => json(remove_model(app, &id)?),
        Command::ListDevices => {
            // The audio files the profiles chose as their device, so that
            // they stay in the picker like an interface that is plugged in.
            let files: Vec<String> = load_config(app)?
                .profiles
                .iter()
                .map(|p| p.device_id.clone())
                .filter(|id| id.starts_with(audio_core::file_backend::PREFIX))
                .collect();
            json(session::list_devices(&files).map_err(|err| err.to_string())?)
        }
        Command::ProbeAudioFile { path } => {
            if remote {
                return Err("audio files are chosen on the machine itself".into());
            }
            json(session::probe_audio_file(&path).map_err(|err| err.to_string())?)
        }
        Command::ListLanguages => json(list_languages(app)?),
        Command::SetRules { mut rules } => {
            if remote {
                // What the remote compiled from the redacted configuration:
                // each webhook is a name, and only a name the machine handed
                // out becomes a request again.
                let known = load_config(app)?.webhooks_by_fingerprint(&state(app)?.remote.secret());
                for rule in &mut rules {
                    rule.webhook = rule
                        .webhook
                        .take()
                        .and_then(|sent| known.get(&sent.url).cloned());
                }
            }
            json(set_rules(app, rules)?)
        }
        Command::SessionSnapshot => json(session_snapshot(app)?),
        Command::ClearCommunication => json(clear_communication(app)?),
        // On a blocking thread: starting a session loads the model, which on
        // a machine's first ever start is eight seconds of Metal shader
        // compilation. Held on the async runtime that would be eight seconds
        // in which no remote client is served.
        Command::StartSession { config } => {
            let app = app.clone();
            let started =
                tauri::async_runtime::spawn_blocking(move || crate::start_session(&app, config))
                    .await
                    .map_err(|err| format!("the session could not be started: {err}"))??;
            json(started)
        }
        Command::StopSession => json(stop_session(app)?),
        Command::UpdateStreamConfig { update } => json(update_stream_config(app, update)?),
        Command::UpdateTuning { tuning } => json(update_tuning(app, tuning)?),
        Command::UpdateVocabulary { vocabulary } => json(update_vocabulary(app, vocabulary)?),
        // On a blocking thread, like Start: opening an audio device is a
        // driver call that can take a moment, and the async runtime is also
        // what serves the LAN remote.
        Command::StartMonitor { config } => {
            let app = app.clone();
            tauri::async_runtime::spawn_blocking(move || start_monitor(&app, config))
                .await
                .map_err(|err| format!("the meters could not be started: {err}"))??;
            json(())
        }
        Command::StopMonitor => json(stop_monitor(app)?),
        Command::SetMonitorGain { stream_id, gain_db } => {
            json(set_monitor_gain(app, stream_id, gain_db)?)
        }
        Command::ListInterfaces => json(remote::interfaces()),
        Command::RemoteStatus => {
            let status = remote_status(app)?;
            if remote {
                json(status.for_remote())
            } else {
                json(status)
            }
        }
        Command::WebhookStatus => json(state(app)?.webhooks.status()),
        Command::ListOutputDevices => json(
            tauri::async_runtime::spawn_blocking(crate::outputs::list_output_devices)
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| err.to_string())?,
        ),
        Command::PlayReplay { segments } => {
            if remote {
                // The host's headphones are not the remote's: a browser on
                // the LAN hears a bubble through `replay_wav`, in its own
                // ears.
                return Err("a remote plays replays in the browser".into());
            }
            // A line read from another instance (P29): its audio is over
            // there, fetched and played here, on this machine's own output.
            if segments
                .first()
                .is_some_and(|key| crate::sources::is_remote_session(key.session_id))
            {
                let audio = crate::sources::replay_samples(app, &segments).await?;
                let app = app.clone();
                return json(
                    tauri::async_runtime::spawn_blocking(move || {
                        state(&app)?.outputs.play_samples(audio)
                    })
                    .await
                    .map_err(|err| err.to_string())??,
                );
            }
            let app = app.clone();
            json(
                tauri::async_runtime::spawn_blocking(move || {
                    let state = state(&app)?;
                    state.outputs.play(&state.replay, &segments)
                })
                .await
                .map_err(|err| err.to_string())??,
            )
        }
        Command::StopReplay => {
            if !remote {
                state(app)?.outputs.stop_replay();
            }
            json(())
        }
        Command::ReplayWav { segments } => {
            if segments
                .first()
                .is_some_and(|key| crate::sources::is_remote_session(key.session_id))
            {
                return json(crate::sources::replay_wav(app, &segments).await?);
            }
            json(replay_wav(app, &segments)?)
        }
        Command::ReplayHorizon => json(state(app)?.replay.horizon()),
        Command::ShoutboxStatus => json(state(app)?.outputs.current_status()),
        Command::SetShoutboxLive { trim_db, muted } => {
            state(app)?.outputs.set_live(trim_db, muted);
            json(())
        }
        Command::SetSolo { stream_id, soloed } => {
            if remote {
                // The host's headphones, like a replay: nothing a browser on
                // the LAN would hear.
                return Err("a remote cannot listen to the inputs".into());
            }
            // Blocking: a solo may open the listen output, which is a driver
            // call.
            let handle = app.clone();
            let solo = tauri::async_runtime::spawn_blocking(move || {
                state(&handle)?.outputs.set_solo(stream_id, soloed)
            })
            .await
            .map_err(|err| err.to_string())??;
            crate::broadcast(app, crate::EVENT_SOLO, solo.clone());
            json(solo)
        }
        Command::SoloStatus => json(state(app)?.outputs.solo.state()),
        Command::SourcesStatus => json(state(app)?.sources.statuses()),
        Command::DiscoverServers => {
            let state = state(app)?;
            state.discovery.browse(app);
            json(state.discovery.servers())
        }
        Command::ProbeServer { address, port } => {
            if remote {
                return Err("only the machine itself can add an instance".into());
            }
            json(crate::sources::probe(&address, port).await?)
        }
    }
}

/// A bubble's audio as a base64 WAV at 16 kHz, which every browser plays.
fn replay_wav<R: Runtime>(
    app: &AppHandle<R>,
    segments: &[crate::replay::ClipKey],
) -> Result<crate::outputs::ReplayWav, String> {
    let audio = state(app)?
        .replay
        .assemble(segments)
        .ok_or_else(|| "This audio is no longer held.".to_string())?;
    Ok(crate::outputs::ReplayWav {
        duration_ms: (audio.len() as u64 * 1000) / audio_core::SAMPLE_RATE as u64,
        wav: crate::replay::base64(&crate::replay::wav(&audio, audio_core::SAMPLE_RATE)),
    })
}

/// A result on its way back through either transport.
///
/// Failing to serialise an answer is a bug in a struct on this side, not
/// something the caller did — so it is logged with the type that could not be
/// written and reported as the flat string both transports carry.
fn json<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|err| {
        tracing::error!(error = %err, type_name = std::any::type_name::<T>(), "an answer could not be serialised");
        err.to_string()
    })
}

/// The state, or the reason there is none.
///
/// Every command starts here rather than taking a `tauri::State` argument: the
/// socket has an `AppHandle` and no Tauri command context, and one lookup that
/// both transports make is better than two ways of reaching the same value.
fn state<R: Runtime>(app: &AppHandle<R>) -> Result<tauri::State<'_, AppState>, String> {
    app.try_state::<AppState>()
        .ok_or_else(|| "the application state is not ready".to_string())
}

/// The stored configuration, or the default one.
///
/// Infallible on purpose where it can be: a first start, an unreadable file
/// and a file from a newer version all come back as an empty configuration and
/// a log line rather than as an error the UI would have to render instead of
/// the app. What it cannot paper over is not knowing where to look, which is
/// the one case that also makes saving impossible and therefore has to be
/// visible.
fn load_config<R: Runtime>(app: &AppHandle<R>) -> Result<Config, String> {
    Ok(crate::config::load(&state(app)?.config_path()?))
}

/// Writes the whole configuration.
///
/// The whole of it, not a patch: it is a few kilobytes that a human edits at
/// human speed, and a partial update would need the two sides to agree on
/// which half is authoritative — which is exactly the drift the single file
/// exists to avoid. That is also what makes a remote save safe: it is
/// last-write-wins, and the side that lost is told.
async fn save_config<R: Runtime>(
    app: &AppHandle<R>,
    caller: Caller,
    config: Config,
) -> Result<(), String> {
    let path = state(app)?.config_path()?;
    let secret = state(app)?.remote.secret();
    // What only the machine may write, put back from the file before anything
    // else looks at a save from the remote — see `Config::from_remote`.
    let config = match caller {
        Caller::Window => config,
        Caller::Remote => config.from_remote(&crate::config::load(&path), &secret),
    };
    // Through the same tidying the file gets on the way in, so that what is
    // compared below is two configurations in one form rather than one of each.
    let config = config.sanitised();

    // Already what the file says: no write, and above all no announcement.
    //
    // The announcement is the point. Every view adopts a configuration change
    // it did not make, and adopting is a state change, which schedules that
    // view's own save. A view that then writes back what it was given — an
    // older one, or one whose round trip is not quite exact — turns one save
    // into a conversation that nothing ends: the configuration bounces between
    // two peers several times a second, and every field on the Settings page
    // is rebuilt under the cursor on each pass. The views are careful not to
    // start that (see `agreed` in `App.svelte`), but care in one view is not a
    // property of the system. This is: a configuration that changes nothing
    // changes nothing, whoever sent it and whatever version they are running.
    if crate::config::load(&path) == config {
        // The listener still gets a look in, because it can disagree with a
        // file that has not changed: a bind that failed — the port taken, the
        // address gone — leaves the setting on and nothing served, and
        // returning here would mean the only way to try again is to change a
        // field and change it back. `apply` is a no-op when the listener
        // already matches, so this costs the ordinary save nothing.
        remote::apply(app, &config.remote).await;
        crate::apply_outputs(app, &config);
        crate::sources::apply(app, &config);
        return Ok(());
    }

    crate::config::save(&path, &config).map_err(|err| {
        // With the chain of causes, which the UI string flattens away.
        tracing::error!(error = ?err, "saving the configuration failed");
        err.to_string()
    })?;

    // The listener follows the file, here and at startup, and nowhere else
    // (P16). A separate "enable the remote" command would be a second writer
    // of the same setting, and the two would disagree the first time a save
    // and a click landed together.
    remote::apply(app, &config.remote).await;
    // The outputs follow it the same way (P22, P26): a shoutbox switched on
    // on the Settings page is switched on here, and nowhere else.
    crate::apply_outputs(app, &config);
    // And the subscriptions (P29), with which rows show which remote channel.
    crate::sources::apply(app, &config);
    // The instances reading this one along learn what it offers now: a
    // channel renamed here is renamed in their lists.
    state(app)?
        .remote
        .publish_feed(&crate::feed::Frame::Channels {
            channels: crate::feed::channels(&config),
        });

    // Announced to every view, which is how a detached group window (P7)
    // learns that its group was renamed, refilled or switched to another
    // profile — and how the local Settings page hears about a save made from
    // the LAN remote (P16). The window that saved recognises its own echo.
    //
    // After the write, not before: a view that reacted to a configuration the
    // disk then refused would be showing something nothing else agrees with.
    //
    // Split: the remote is shown the configuration without the machine's
    // half, for `Config::for_remote`'s reasons.
    let shown = config.for_remote(&secret);
    crate::broadcast_split(app, EVENT_CONFIG, config, &shown);
    Ok(())
}

// --- The model manager (P11) ---------------------------------------------

/// The catalogue, what of it is installed, and which model a session would
/// actually start with.
///
/// One command rather than three, because the three answers are only useful
/// together: "small is installed" means nothing without "and it is the one in
/// use", and the page would otherwise render a picker and its active state
/// from two round trips that can disagree.
fn list_models<R: Runtime>(
    app: &AppHandle<R>,
    selection: Option<SelectionArg>,
) -> Result<models::ModelsView, String> {
    let state = state(app)?;
    let selection = match selection {
        Some(arg) => arg.into(),
        None => state.selection(),
    };
    Ok(models::view(&state.models_dir()?, &selection))
}

/// Fetches one catalogue model, resuming an interrupted attempt.
///
/// Returns as soon as the download is *running*, not when it finishes: this is
/// minutes of work, and a command that blocked for it would freeze the window
/// and hit Tauri's own timeouts. Progress arrives as `model-progress` events,
/// which is also what a resumed or cancelled download reports through — and,
/// since those events reach the remote too, a download started in the browser
/// draws its bar on the local Settings page as well.
async fn download_model<R: Runtime>(app: &AppHandle<R>, id: String) -> Result<(), String> {
    let entry = models::entry(&id)
        .filter(|e| e.offered())
        .ok_or_else(|| format!("no such model: {id}"))?;
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // The lock is taken and dropped before anything is awaited: a guard held
    // across an await point is a guard held for as long as the download runs.
    let dir = {
        let state = state(app)?;
        let dir = state.models_dir()?;
        let mut downloads = state
            .downloads
            .lock()
            .map_err(|_| "download state poisoned".to_string())?;
        // Pressing the button twice — or pressing it locally while the remote
        // presses it too — must not start two writers on one part file. They
        // would interleave, and only the checksum at the end would notice,
        // after both had run to completion.
        if downloads.contains_key(&id) {
            return Err(format!("{id} is already downloading"));
        }
        downloads.insert(id.clone(), std::sync::Arc::clone(&cancel));
        dir
    };

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let progress_app = app.clone();
        let result = models::download(entry, &dir, cancel, move |progress| {
            crate::broadcast(&progress_app, EVENT_MODEL_PROGRESS, progress);
        })
        .await;

        // Cleared before the failure is reported, so that the retry the
        // operator is about to press is not refused as "already downloading".
        if let Some(state) = app.try_state::<AppState>() {
            if let Ok(mut downloads) = state.downloads.lock() {
                downloads.remove(&id);
            }
        }

        if let Err(err) = result {
            // Cancelling is not a failure and has already reported itself.
            if err.to_string() == "cancelled" {
                tracing::info!(id, "download cancelled");
                return;
            }
            tracing::error!(id, error = ?err, "downloading a model failed");
            crate::broadcast(
                &app,
                EVENT_MODEL_PROGRESS,
                models::Progress {
                    id,
                    received: 0,
                    total: entry.bytes(),
                    stage: models::Stage::Failed,
                    message: Some(err.to_string()),
                },
            );
        }
    });

    Ok(())
}

/// Stops a download in flight. What has arrived is kept, so pressing download
/// again continues rather than starts over.
fn cancel_download<R: Runtime>(app: &AppHandle<R>, id: &str) -> Result<(), String> {
    let state = state(app)?;
    let downloads = state
        .downloads
        .lock()
        .map_err(|_| "download state poisoned".to_string())?;
    if let Some(cancel) = downloads.get(id) {
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

/// Deletes an installed model, and any half-finished download of it.
///
/// Worth having rather than leaving to the Finder: these are the largest files
/// the app ever writes, in a directory macOS does its best to hide — and the
/// remote operator has no Finder on this machine at all.
fn remove_model<R: Runtime>(app: &AppHandle<R>, id: &str) -> Result<(), String> {
    models::remove(&state(app)?.models_dir()?, id).map_err(|err| {
        tracing::error!(error = ?err, "removing a model failed");
        err.to_string()
    })
}

/// Every language the sidecar can be given, for the picker on the channel
/// setup.
///
/// Fetched from whisper.cpp rather than listed here, so that no language list
/// exists anywhere in this repository: adding one is a whisper.cpp version,
/// never a code change of ours.
fn list_languages<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<Vec<whisper_protocol::Language>, String> {
    let state = state(app)?;
    let mut cached = state
        .languages
        .lock()
        .map_err(|_| "language list poisoned")?;
    if let Some(languages) = cached.as_ref() {
        return Ok(languages.clone());
    }

    let languages = crate::worker::list_languages().map_err(|err| {
        tracing::error!(error = ?err, "asking the sidecar for its language list failed");
        err.to_string()
    })?;
    *cached = Some(languages.clone());
    Ok(languages)
}

// --- Rules (P19) ----------------------------------------------------------

/// Compiles the rules. Sent by the UI whenever they change, and once at
/// startup with what the configuration file held.
///
/// They arrive **compiled**, with every group already resolved into the stream
/// ids of its members: groups are the frontend's, the backend has never had a
/// notion of one, and a rule is evaluated against a stream id. See
/// [`crate::rules`].
///
/// Not read from the configuration file here, for the same reason
/// `list_models` takes its selection as an argument: Settings saves through a
/// debounce, so the file is a second behind the rule that was just written —
/// and a rule that only starts working a second after it was entered is a rule
/// nobody can tell is working.
///
/// Replacing the whole list rather than patching one rule, like `save_config`
/// and for its reason: the list is short, a human edits it at human speed, and
/// a partial update would need the two sides to agree on which half is
/// authoritative. It also resets the rate limits, which is the right answer —
/// a rule that was just edited is a new rule.
fn set_rules<R: Runtime>(app: &AppHandle<R>, rules: Vec<CompiledRule>) -> Result<(), String> {
    let compiled = Rules::compile(rules);
    tracing::info!(rules = compiled.len(), "rules compiled");
    *state(app)?
        .rules
        .lock()
        .map_err(|_| "the rule list is poisoned".to_string())? = compiled;
    Ok(())
}

// --- The chat, and the views onto it (P7, P16) ----------------------------

/// The chat as it stands: every transcript still held, the sessions' zero
/// points, and the session state.
///
/// Asked for once by every view as it opens, and again by a remote client that
/// reconnects. The main window uses it to come back from a reload with its
/// chat intact; a detached group window uses it because it is opened in the
/// middle of a show and would otherwise start blank while the room is full of
/// things that were already said; a browser uses it for both reasons at once.
///
/// Bounded by the same in-memory history every other view is caught up from
/// (see [`crate::history::CAPACITY`]), so a client that slept longer than the
/// buffer resumes from what is left rather than from nothing.
fn session_snapshot<R: Runtime>(app: &AppHandle<R>) -> Result<crate::history::Snapshot, String> {
    Ok(state(app)?
        .history
        .lock()
        .map_err(|_| "the chat history is poisoned".to_string())?
        .snapshot())
}

/// Empties the chat — every transcript, in every group, from every session and
/// in every view.
///
/// A backend command rather than each view clearing itself, which is what it
/// was while there was only one window. With several views onto one chat, the
/// action has to happen in the one place they are all caught up from,
/// otherwise a group window or a browser would keep showing what the main
/// window was just told had been deleted.
///
/// Changes no configuration: channels, colours, groups and the vocabulary all
/// survive it. The confirmation is the caller's — see `ClearCommunication`.
fn clear_communication<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    state(app)?
        .history
        .lock()
        .map_err(|_| "the chat history is poisoned".to_string())?
        .clear();
    // The same crew communication, so it goes with the chat (P22).
    state(app)?.replay.clear();
    crate::broadcast(app, EVENT_CLEARED, ());
    Ok(())
}

pub(crate) fn stop_session<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let session = state(app)?
        .session
        .lock()
        .map_err(|_| "session state poisoned")?
        .take();
    if let Some(session) = session {
        session.stop();
    }
    Ok(())
}

/// Opens the device for metering, unless it is already open on the same one.
///
/// Refused while a session runs, rather than quietly taking the device from
/// it: the session's meters are the same meters, so there is nothing to gain
/// and a running show to lose.
fn start_monitor<R: Runtime>(app: &AppHandle<R>, config: SessionConfig) -> Result<(), String> {
    let state = state(app)?;

    if state
        .session
        .lock()
        .map_err(|_| "session state poisoned")?
        .as_ref()
        .is_some_and(|session| !session.is_finished())
    {
        return Err("a session is running; its meters are already live".into());
    }

    let mut slot = state.monitor.lock().map_err(|_| "monitor state poisoned")?;

    if slot.as_ref().is_some_and(|monitor| monitor.covers(&config)) {
        return Ok(());
    }

    // Closed before the next is opened: some interfaces hand out one input
    // stream at a time, and an app that asks for a second while holding the
    // first is an app that cannot change its own channel map.
    if let Some(previous) = slot.take() {
        previous.stop();
    }

    let events: Arc<dyn session::EventSink> = crate::events(app)?;
    match crate::monitor::Monitor::start(&config, events, Arc::clone(&state.outputs.solo)) {
        Ok(monitor) => {
            *slot = Some(monitor);
            Ok(())
        }
        Err(err) => {
            // Logged with its chain of causes, and reported flat — but not as
            // a failed session, because none was started. The Settings page
            // shows it beside the meters it asked for.
            tracing::warn!(error = ?err, "the input could not be metered");
            Err(err.to_string())
        }
    }
}

pub(crate) fn stop_monitor<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let monitor = state(app)?
        .monitor
        .lock()
        .map_err(|_| "monitor state poisoned")?
        .take();
    if let Some(monitor) = monitor {
        monitor.stop();
    }
    Ok(())
}

/// Trims a metered channel. Silently does nothing when nothing is being
/// metered: the knob's real record is the stored configuration, which the
/// Settings page has already written, and a knob that throws because the
/// device happens to be closed would be a knob that cannot be turned while
/// the interface is unplugged.
fn set_monitor_gain<R: Runtime>(
    app: &AppHandle<R>,
    stream_id: u16,
    gain_db: i32,
) -> Result<(), String> {
    if let Some(monitor) = state(app)?
        .monitor
        .lock()
        .map_err(|_| "monitor state poisoned")?
        .as_ref()
    {
        monitor.set_gain(stream_id, audio_core::gain::clamp_db(gain_db));
    }
    Ok(())
}

/// Changes one channel of the session that is running.
///
/// A command rather than a restart, because the two things it can change —
/// the label and the language — are the two an operator gets wrong while the
/// room is already talking, and Stop is what they will not press to fix them.
/// What it cannot change is the device channel: the channel map is fixed when
/// capture opens, so a repatch is honestly a restart. See
/// [`session::StreamUpdate`].
///
/// Answers with the running state and announces it, so the Settings page that
/// asked, a detached group window and a browser on the LAN all take the new
/// mapping from the backend rather than each from its own copy of the setup.
///
/// Refused when nothing is running: there is no stream to update, and
/// silently succeeding would leave a page showing a change that took effect
/// nowhere. The *stored* setup is edited on the Settings page like always —
/// this is the live session, and the configuration file keeps its one writer.
fn update_stream_config<R: Runtime>(
    app: &AppHandle<R>,
    update: StreamUpdate,
) -> Result<SessionState, String> {
    let state = state(app)?;
    let session = state.session.lock().map_err(|_| "session state poisoned")?;
    let session = session
        .as_ref()
        .ok_or_else(|| "no session is running".to_string())?;
    session.update_stream(update).map_err(|err| {
        tracing::error!(error = ?err, "updating a running stream failed");
        err.to_string()
    })
}

/// Pushes the thresholds into the running session, if there is one.
///
/// Unlike `update_stream_config` this does not refuse when nothing is running.
/// The two are asking different things: a stream update names a stream that
/// has to exist, while these three numbers are the app's settings — they are
/// stored either way, and the next Start reads them from the file. Refusing
/// would put "no session is running" on the Settings page every time somebody
/// set up before a show.
fn update_tuning<R: Runtime>(
    app: &AppHandle<R>,
    tuning: crate::config::Tuning,
) -> Result<(), String> {
    let state = state(app)?;
    let session = state.session.lock().map_err(|_| "session state poisoned")?;
    if let Some(session) = session.as_ref() {
        session.update_tuning(tuning);
    }
    Ok(())
}

/// Carries an edited vocabulary into the running session, if there is one.
/// Without one there is nothing to reach: the next Start sends it itself.
fn update_vocabulary<R: Runtime>(
    app: &AppHandle<R>,
    vocabulary: Option<String>,
) -> Result<(), String> {
    let state = state(app)?;
    let session = state.session.lock().map_err(|_| "session state poisoned")?;
    if let Some(session) = session.as_ref() {
        session.update_vocabulary(vocabulary);
    }
    Ok(())
}

fn remote_status<R: Runtime>(app: &AppHandle<R>) -> Result<remote::Status, String> {
    Ok(state(app)?.remote.status())
}

/// The Tauri half of the bridge: one command, carrying which command.
///
/// One entry point rather than sixteen `#[tauri::command]`s, so that the
/// desktop and the LAN remote reach [`dispatch`] the same way. Adding a
/// command is one arm of [`Command`] and one line of the frontend's typed
/// wrapper; there is nowhere left to add it to only one of the two views.
#[tauri::command]
pub async fn command<R: Runtime>(app: AppHandle<R>, request: Command) -> Result<Value, String> {
    dispatch(&app, Caller::Window, request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire shape both transports send. Pinned by a test because it is the
    /// one thing the Tauri bridge and the LAN remote's socket have to agree on
    /// character for character, and neither of them would fail loudly: a
    /// misspelled command is a rejected call in the browser and a working app
    /// on the desktop, or the other way round.
    #[test]
    fn a_call_names_its_command_and_carries_its_arguments() {
        let call: Command = serde_json::from_str(
            r#"{"command":"set_rules","args":{"rules":[{"name":"Feuer","words":["Feuer"],"streams":null,"actions":["highlight"],"minIntervalMs":0}]}}"#,
        )
        .expect("a call with arguments");

        match call {
            Command::SetRules { rules } => {
                assert_eq!(rules.len(), 1);
                assert_eq!(rules[0].words, ["Feuer"]);
            }
            other => panic!("read as {other:?}"),
        }
    }

    /// A command that takes nothing sends nothing. Without this the frontend
    /// would have to send an empty object for half the calls it makes, and the
    /// half that forgot would be rejected.
    #[test]
    fn a_command_without_arguments_needs_no_arguments() {
        assert!(matches!(
            serde_json::from_str::<Command>(r#"{"command":"stop_session"}"#),
            Ok(Command::StopSession)
        ));
    }

    /// camelCase on the wire, snake_case in Rust — the frontend is the one
    /// writing these, and it writes JavaScript.
    #[test]
    fn arguments_arrive_as_a_frontend_writes_them() {
        let call: Command = serde_json::from_str(
            r#"{"command":"list_models","args":{"selection":{"model":"small-q5_1","vadModel":null,"modelPath":null}}}"#,
        )
        .expect("a selection");

        match call {
            Command::ListModels {
                selection: Some(selection),
            } => assert_eq!(selection.model.as_deref(), Some("small-q5_1")),
            other => panic!("read as {other:?}"),
        }
    }

    /// The part of an update that is not being changed may be left out (P6).
    ///
    /// Both transports send this, and the browser one sends hand-written JSON
    /// over a socket: a shape that insisted on `"language": null` to rename a
    /// channel would be a rejected call there and a working one on the desktop.
    #[test]
    fn an_update_may_change_one_field_and_leave_the_other_alone() {
        let call: Command = serde_json::from_str(
            r#"{"command":"update_stream_config","args":{"update":{"streamId":2,"label":"Inspizienz"}}}"#,
        )
        .expect("an update carrying only a label");

        match call {
            Command::UpdateStreamConfig { update } => {
                assert_eq!(update.stream_id, 2);
                assert_eq!(update.label.as_deref(), Some("Inspizienz"));
                assert_eq!(update.language, None, "nothing said is nothing changed");
                assert_eq!(update.gain_db, None);
                assert_eq!(update.muted, None);
            }
            other => panic!("read as {other:?}"),
        }
    }

    /// The trim travels the same way, and on its own: the knob is dragged
    /// while a show runs, and every pointer event would otherwise restate a
    /// label and a language it is not touching.
    #[test]
    fn an_update_may_carry_only_a_trim() {
        let call: Command = serde_json::from_str(
            r#"{"command":"update_stream_config","args":{"update":{"streamId":2,"gainDb":-6}}}"#,
        )
        .expect("an update carrying only a trim");

        match call {
            Command::UpdateStreamConfig { update } => {
                assert_eq!(update.gain_db, Some(-6));
                assert_eq!(update.label, None);
            }
            other => panic!("read as {other:?}"),
        }
    }

    /// And so does the mute, which is the one an operator presses in a hurry:
    /// a channel filling the chat with a dressing room is silenced with one
    /// flag, not with a restatement of the setup around it.
    #[test]
    fn an_update_may_carry_only_a_mute() {
        let call: Command = serde_json::from_str(
            r#"{"command":"update_stream_config","args":{"update":{"streamId":2,"muted":true}}}"#,
        )
        .expect("an update carrying only a mute");

        match call {
            Command::UpdateStreamConfig { update } => {
                assert_eq!(update.muted, Some(true));
                assert_eq!(update.gain_db, None);
                assert_eq!(update.label, None);
            }
            other => panic!("read as {other:?}"),
        }
    }

    /// The metering calls, in the shape the browser peer writes by hand.
    ///
    /// `start_monitor` deliberately takes the same argument as `start_session`
    /// — one channel list, one meaning of "stream 2" — and the trim call is
    /// two flat fields rather than the session's nested update, because there
    /// is no session here to update.
    #[test]
    fn the_metering_calls_read_as_they_are_written() {
        let start: Command = serde_json::from_str(
            r#"{"command":"start_monitor","args":{"config":{"deviceId":"uid:1","streams":[{"channel":2,"label":"Regie","language":"de","gainDb":6}]}}}"#,
        )
        .expect("a start_monitor call");

        match start {
            Command::StartMonitor { config } => {
                assert_eq!(config.device_id, "uid:1");
                assert_eq!(config.streams[0].channel, 2);
                assert_eq!(config.streams[0].gain_db, 6);
            }
            other => panic!("read as {other:?}"),
        }

        let gain: Command = serde_json::from_str(
            r#"{"command":"set_monitor_gain","args":{"streamId":1,"gainDb":-3}}"#,
        )
        .expect("a set_monitor_gain call");

        match gain {
            Command::SetMonitorGain { stream_id, gain_db } => {
                assert_eq!(stream_id, 1);
                assert_eq!(gain_db, -3);
            }
            other => panic!("read as {other:?}"),
        }

        assert!(serde_json::from_str::<Command>(r#"{"command":"stop_monitor"}"#).is_ok());
    }

    /// A command nobody defined is a rejected call, not a silently ignored
    /// one: the browser peer is built on this layer, and a call that vanishes
    /// is a button that does nothing for no stated reason.
    #[test]
    fn an_unknown_command_is_refused() {
        assert!(serde_json::from_str::<Command>(r#"{"command":"delete_everything"}"#).is_err());
    }
}
