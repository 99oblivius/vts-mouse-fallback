//! The `VTube` Studio side: one session per connection that watches the face state and
//! injects the fallback's parameters every tick, plus the `--params` diagnostic.

use std::collections::HashMap;
use std::fs::File;
use std::future::Future;
use std::io::{LineWriter, Write};
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};
use vtubestudio::data::{
    ErrorId, Event, EventSubscriptionRequest, FaceFoundRequest, InjectParameterDataMode,
    InjectParameterDataRequest, InputParameterListRequest, ParameterValue, ParameterValueRequest,
    StatisticsRequest, TrackingStatusChangedEventConfig,
};
use vtubestudio::{Client, ClientEvent, ClientEventStream, Error, ErrorKind};

use crate::blend::{self, Debounce};
use crate::settings::{self, Rule, Settings, Source, Tracker};

// ---- Identity and timing ----------------------------------------------------------------

/// Plugin identity VTS shows in its permission prompt and stores the token under.
const PLUGIN: &str = "mouse-fallback";
const DEVELOPER: &str = "livia";
const RETRY: Duration = Duration::from_secs(1);
/// A request VTS has not answered by then is treated as a dead connection: the client
/// library never times out, so a VTS that stops answering without closing the socket
/// would otherwise stall the fallback for good.
const STALL: Duration = Duration::from_secs(5);
/// Repeated errors reach the status at most this often.
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(1);
/// Shown in VTS mode when `VBridger` is tracking or another plugin holds the parameters:
/// the two would block each other's injections.
const WRONG_TRACKER: &str =
    "Another plugin drives these parameters. For VBridger, set Tracker to VBridger.";
/// Longest time one tick may account for, two of the slowest ticks: after a suspend or a
/// slow read, the ramp and debounce resume where they were instead of jumping.
const MAX_TICK_MS: f32 = 2000.0 / *settings::RATE_HZ.start() as f32;
/// VTS answers one request per connection per frame, so reads spread over separate
/// connections of this same plugin cost one frame together instead of one each.
const MAX_READERS: usize = 8;
/// Caps `--trace` output so a forgotten flag cannot fill a disk.
const TRACE_LIMIT: u64 = 200 * 1024 * 1024;
const DUMP_DURATION: Duration = Duration::from_secs(30);
const DUMP_INTERVAL: Duration = Duration::from_millis(200);

// ---- Parameters -------------------------------------------------------------------------

/// `VBridger`'s 0/1 face flag. VTS's own face-found state only reflects its built-in
/// tracker, never a plugin, so under `VBridger` this is the only face signal there is.
const VBRIDGER_FLAG: &str = "VBridgerFaceFound";
const MOUSE_X: &str = "MousePositionX";
const MOUSE_Y: &str = "MousePositionY";

// ---- State ------------------------------------------------------------------------------

/// What the UI shows: the current blend and the latest error, and the source gauges.
#[derive(Default)]
pub struct Status {
    pub weight: f64,
    pub error: String,
    /// Set by the UI while it shows the gauges; sampling every rule costs mouse reads
    /// and smoothing steps the fallback would otherwise skip while idle.
    pub preview: bool,
    /// Per `Settings::rules` index, the source reading as `blend::fraction`s: raw, then
    /// smoothed. Written each tick while `preview`; cleared when a session ends.
    pub gauges: Vec<(f32, f32)>,
}

/// Fallback state for one connection, rebuilt on every (re)connect.
struct State {
    face: Debounce,
    /// VTS's own face-found state, from its tracking events.
    raw_found: bool,
    /// `VBridger`'s face flag as last read; `None` until read. VTS keeps the parameter
    /// after `VBridger` quits and reverts it to 0 within a second or two.
    vbridger: Option<bool>,
    driving: bool,
    /// Blend toward the fallback, 0..=1.
    weight: f64,
    last_tick: Instant,
    mouse: (f64, f64),
    /// Smoothed source reading per parameter.
    smoothed: HashMap<String, f64>,
    /// The add currently applied per parameter; VTS holds it until replaced.
    applied: HashMap<String, f64>,
    /// The base each add is computed against, per parameter. See `blend::hold_base`.
    held: HashMap<String, f64>,
    /// Whether the last tick injected in "add" mode; adds and bases from the other mode
    /// are meaningless and dropped on a switch.
    add: bool,
    session: Instant,
    last_error: Option<Instant>,
}

impl State {
    fn new(raw_found: bool, vbridger: Option<bool>) -> Self {
        Self {
            face: Debounce::new(raw_found || vbridger == Some(true)),
            raw_found,
            vbridger,
            driving: false,
            weight: 0.0,
            last_tick: Instant::now(),
            mouse: (0.0, 0.0),
            smoothed: HashMap::new(),
            applied: HashMap::new(),
            held: HashMap::new(),
            add: false,
            session: Instant::now(),
            last_error: None,
        }
    }

    /// Whether a rate-limited error may be reported now; marks it reported if so.
    fn error_due(&mut self) -> bool {
        let due = self
            .last_error
            .is_none_or(|last| last.elapsed() > ERROR_LOG_INTERVAL);
        if due {
            self.last_error = Some(Instant::now());
        }
        due
    }
}

enum Outcome {
    EndpointChanged,
    Retry,
}

/// The session's connection plus extra reader connections of the same plugin.
struct Link {
    client: Client,
    readers: Vec<Client>,
    token: Option<String>,
    url: String,
}

impl Link {
    fn grow_readers(&mut self, wanted: usize) {
        // Without a token every extra connection would raise its own permission popup.
        let Some(token) = &self.token else {
            return;
        };
        while self.readers.len() < wanted.min(MAX_READERS) {
            let (client, mut events) = connect(&self.url, Some(token.clone()));
            tokio::spawn(async move { while events.next().await.is_some() {} });
            self.readers.push(client);
        }
    }
}

/// One parameter of a push: its id, the value read for it (add mode) and the value sent.
type Sent = (String, Option<f64>, f64);

// ---- Trace ------------------------------------------------------------------------------

/// Per-tick CSV of what the fallback read and sent, for diagnosing a tracker's loss
/// behavior on a machine where it cannot be observed directly.
struct Trace {
    out: LineWriter<File>,
    written: u64,
    started: Instant,
}

impl Trace {
    fn open() -> Option<Self> {
        let path = settings::trace_path();
        let file = File::create(&path).ok()?;
        log!("trace: writing {}", path.display());
        let mut trace = Self {
            out: LineWriter::new(file),
            written: 0,
            started: Instant::now(),
        };
        trace.line("t_ms,flag,face_found,weight,parameter:read:held:sent|...");
        Some(trace)
    }

    fn line(&mut self, text: &str) {
        if self.written >= TRACE_LIMIT {
            return;
        }
        self.written += text.len() as u64 + 1;
        let _ = writeln!(self.out, "{text}");
    }

    async fn session(&mut self, client: &mut Client, state: &State) {
        if let Some(Ok(stats)) = within(client.send(&StatisticsRequest {})).await {
            self.line(&format!(
                "# session: VTS {} at {} fps, vbridger flag {:?}",
                stats.vtubestudio_version, stats.framerate, state.vbridger
            ));
        }
    }

    fn tick(&mut self, state: &State, flag: Option<f64>, sent: &[Sent]) {
        let format = |value: Option<f64>| value.map_or(String::new(), |v| format!("{v:.3}"));
        let fields: Vec<String> = sent
            .iter()
            .map(|(id, read, value)| {
                let held = format(state.held.get(id).copied());
                format!("{id}:{}:{held}:{value:.3}", format(*read))
            })
            .collect();
        self.line(&format!(
            "{},{},{},{:.3},{}",
            self.started.elapsed().as_millis(),
            flag.map_or(String::new(), |v| format!("{v:.0}")),
            u8::from(state.face.found),
            state.weight,
            fields.join("|"),
        ));
    }
}

// ---- Session ----------------------------------------------------------------------------

/// Runs the fallback, restarting it if it panics so one bad tick cannot end it for the
/// rest of the process.
pub fn spawn(
    settings: watch::Receiver<Settings>,
    status: Arc<Mutex<Status>>,
    level: Arc<AtomicU32>,
    trace: bool,
) {
    tokio::spawn(async move {
        let trace = Arc::new(tokio::sync::Mutex::new(trace.then(Trace::open).flatten()));
        loop {
            let task = tokio::spawn(run(
                settings.clone(),
                status.clone(),
                level.clone(),
                trace.clone(),
            ));
            match task.await {
                Err(error) if error.is_panic() => {
                    log!("fallback task panicked, restarting");
                    update(&status, |status| {
                        status.error = "Internal error, restarted".to_owned();
                    });
                    tokio::time::sleep(RETRY).await;
                }
                _ => return,
            }
        }
    });
}

async fn run(
    mut settings: watch::Receiver<Settings>,
    status: Arc<Mutex<Status>>,
    level: Arc<AtomicU32>,
    trace: Arc<tokio::sync::Mutex<Option<Trace>>>,
) {
    let mut trace = trace.lock().await;
    loop {
        let outcome = session(&mut settings, &status, &level, &mut trace).await;
        update(&status, |status| status.gauges.clear());
        match outcome {
            Outcome::EndpointChanged => {}
            Outcome::Retry => tokio::time::sleep(RETRY).await,
        }
    }
}

async fn session(
    settings_rx: &mut watch::Receiver<Settings>,
    status: &Arc<Mutex<Status>>,
    level: &Arc<AtomicU32>,
    trace: &mut Option<Trace>,
) -> Outcome {
    let mut settings = settings_rx.borrow().clone();
    let url = settings.url();
    update(status, |status| status.error.clear());

    let token = Settings::load_token();
    let (client, mut events) = connect(&url, token.clone());
    let mut link = Link {
        client,
        readers: Vec::new(),
        token,
        url,
    };

    let subscribe =
        match EventSubscriptionRequest::subscribe(&TrackingStatusChangedEventConfig::default()) {
            Ok(subscribe) => subscribe,
            Err(error) => {
                update(status, |status| status.error = error.to_string());
                return Outcome::Retry;
            }
        };

    let mut state = match within(sync(&mut link.client, &subscribe)).await {
        Some(Ok((found, vbridger))) => State::new(found, vbridger),
        Some(Err(error)) => {
            update(status, |status| status.error = explain(&error, &link.url));
            return Outcome::Retry;
        }
        None => return stalled(status),
    };
    if let Some(trace) = trace {
        trace.session(&mut link.client, &state).await;
    }

    let mut ticker = ticker_for(settings.rate_hz);

    loop {
        tokio::select! {
            incoming = events.next() => {
                let Some(incoming) = incoming else {
                    return Outcome::Retry;
                };

                match incoming {
                    ClientEvent::NewAuthToken(issued) => {
                        let token = issued.clone();
                        tokio::task::spawn_blocking(move || Settings::save_token(&token));
                        link.token = Some(issued);
                        // Readers holding the replaced token would each ask VTS for
                        // permission again on their next reconnect.
                        link.readers.clear();
                    }
                    ClientEvent::Disconnected => {
                        match within(sync(&mut link.client, &subscribe)).await {
                            Some(Ok((found, vbridger))) => state = State::new(found, vbridger),
                            Some(Err(error)) => {
                                update(status, |status| status.error = explain(&error, &link.url));
                                return Outcome::Retry;
                            }
                            None => return stalled(status),
                        }
                    }
                    ClientEvent::Api(Event::TrackingStatusChanged(tracking)) => {
                        state.raw_found = tracking.face_found;
                    }
                    ClientEvent::Error(error) => {
                        update(status, |status| status.error = explain(&error, &link.url));
                    }
                    _ => {}
                }
            }
            changed = settings_rx.changed() => {
                if changed.is_err() {
                    return Outcome::EndpointChanged;
                }
                let next = settings_rx.borrow().clone();
                if next.url() != link.url {
                    return Outcome::EndpointChanged;
                }
                settings = next;
                ticker = ticker_for(settings.rate_hz);
            }
            _ = ticker.tick() => {
                if tick(&mut link, &mut state, &settings, status, level, trace).await.is_none() {
                    return stalled(status);
                }
            }
        }
    }
}

/// One fallback step: reads the frame, updates face state and weight, pushes and traces.
/// Returns `None` when VTS stopped answering.
async fn tick(
    link: &mut Link,
    state: &mut State,
    settings: &Settings,
    status: &Arc<Mutex<Status>>,
    level: &Arc<AtomicU32>,
    trace: &mut Option<Trace>,
) -> Option<()> {
    let preview = status.lock().is_ok_and(|status| status.preview);
    let rules: Vec<&Rule> = settings.rules.iter().filter(|rule| rule.enabled).collect();
    let add = settings.tracker == Tracker::VBridger;
    if add != state.add {
        state.add = add;
        state.applied.clear();
        state.held.clear();
    }
    // Everything a push needs is read in the same frame as the flag. A tick that only
    // now turns active skips its push and leaves the weight at zero, so the ramp starts
    // on the next tick with fresh reads.
    let active = state.driving || state.weight > 0.0 || (settings.enabled && !state.face.found);
    let needs_mouse = if preview {
        settings.rules.iter().any(|rule| rule.source.is_mouse())
    } else {
        active && rules.iter().any(|rule| rule.source.is_mouse())
    };

    let mut names = vec![VBRIDGER_FLAG.to_owned()];
    if needs_mouse {
        names.push(MOUSE_X.to_owned());
        names.push(MOUSE_Y.to_owned());
    }
    if active && add {
        names.extend(rules.iter().map(|rule| rule.parameter.clone()));
    }
    link.grow_readers(names.len());
    let values = within(read_values(link.readers.clone(), &mut link.client, &names)).await?;
    if let Some(flag) = values[0] {
        state.vbridger = Some(flag > 0.5);
    }
    let mut reads = &values[1..];
    if needs_mouse {
        match (reads[0], reads[1]) {
            (Some(x), Some(y)) => state.mouse = (x, y),
            _ => {
                if state.error_due() {
                    update(status, |status| {
                        status.error = "Mouse position unavailable".to_owned();
                    });
                }
            }
        }
        reads = &reads[2..];
    }
    if !add && state.vbridger == Some(true) && state.error_due() {
        update(status, |status| status.error = WRONG_TRACKER.to_owned());
    }

    let dt_ms = (state.last_tick.elapsed().as_secs_f32() * 1000.0).min(MAX_TICK_MS);
    state.last_tick = Instant::now();
    let vbridger_found = add && state.vbridger == Some(true);
    let found_now = state.raw_found || vbridger_found;
    let (lost_ms, found_ms) = (settings.debounce_lost_ms, settings.debounce_found_ms);
    if state.face.step(found_now, dt_ms, lost_ms, found_ms) {
        let change = if state.face.found { "found" } else { "lost" };
        log!(
            "[{:.2}s] face {change}",
            state.session.elapsed().as_secs_f32()
        );
    }
    state.driving = settings.enabled && !state.face.found;

    let mut sent = Vec::new();
    let previous = state.weight;
    if active {
        state.weight = blend::step_weight(previous, state.driving, dt_ms, settings.ramp_ms);
    }
    let pushing = active && (state.weight > 0.0 || previous > 0.0);

    let pushed = sample(state, &settings.rules, level, pushing, preview, status);

    if pushing {
        let frame = Frame {
            rules: &pushed,
            reads,
            add,
            follow: blend::follow(dt_ms, settings.ramp_ms),
        };
        sent = within(push(&mut link.client, &link.url, state, &frame, status)).await?;
        if state.weight == 0.0 {
            state.applied.clear();
            state.held.clear();
        }
        update(status, |status| status.weight = state.weight);
    }

    if let Some(trace) = trace {
        trace.tick(state, values[0], &sent);
    }
    Some(())
}

/// Advances the smoothing one step for the enabled rules when `pushing` and for every
/// rule when `preview`, each rule at most once, and publishes the gauges when `preview`.
/// Returns the enabled rules with their smoothed readings when `pushing`.
fn sample<'a>(
    state: &mut State,
    rules: &'a [Rule],
    level: &AtomicU32,
    pushing: bool,
    preview: bool,
    status: &Arc<Mutex<Status>>,
) -> Vec<(&'a Rule, f64)> {
    let elapsed = state.session.elapsed().as_secs_f64();
    let mut pushed = Vec::new();
    let mut gauges = Vec::new();
    for rule in rules {
        let push = pushing && rule.enabled;
        if !(push || preview) {
            continue;
        }
        let raw = reading(state, rule.source, level, elapsed);
        let smoothed = blend::smooth(&mut state.smoothed, &rule.parameter, raw, rule.smoothing);
        if push {
            pushed.push((rule, smoothed));
        }
        if preview {
            gauges.push((
                blend::fraction(rule.source, raw) as f32,
                blend::fraction(rule.source, smoothed) as f32,
            ));
        }
    }
    if preview {
        update(status, |status| status.gauges = gauges);
    }
    pushed
}

/// A source's raw reading: mouse axes in -1..=1, every other source in 0..=1.
fn reading(state: &State, source: Source, level: &AtomicU32, elapsed_s: f64) -> f64 {
    match source {
        Source::MouseX => state.mouse.0.clamp(-1.0, 1.0),
        Source::MouseY => state.mouse.1.clamp(-1.0, 1.0),
        Source::Voice => f64::from(crate::audio::read(level)),
        Source::Blink => blend::blink(elapsed_s),
        Source::Fixed => 1.0,
    }
}

fn stalled(status: &Arc<Mutex<Status>>) -> Outcome {
    log!("VTS stopped answering, reconnecting");
    update(status, |status| {
        status.error = "VTube Studio not responding".to_owned();
    });
    Outcome::Retry
}

fn ticker_for(rate_hz: u64) -> tokio::time::Interval {
    let rate = rate_hz.clamp(*settings::RATE_HZ.start(), *settings::RATE_HZ.end());
    let mut ticker = interval(Duration::from_millis(1000 / rate));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker
}

// ---- Requests ---------------------------------------------------------------------------

fn connect(url: &str, token: Option<String>) -> (Client, ClientEventStream) {
    Client::builder()
        .url(url.to_owned())
        .auth_token(token)
        .authentication(PLUGIN, DEVELOPER, None)
        .build_tungstenite()
}

async fn within<T>(future: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout(STALL, future).await.ok()
}

/// Reads VTS's face state, subscribes to its changes and reads `VBridger`'s flag.
async fn sync(
    client: &mut Client,
    subscribe: &EventSubscriptionRequest,
) -> Result<(bool, Option<bool>), Error> {
    let found = client.send(&FaceFoundRequest {}).await?;
    client.send(subscribe).await?;
    let flag = read_value(client, VBRIDGER_FLAG).await;
    Ok((found.found, flag.map(|value| value > 0.5)))
}

/// Reads parameter values, `None` where a parameter does not exist or the read failed.
async fn read_values(
    readers: Vec<Client>,
    fallback: &mut Client,
    names: &[String],
) -> Vec<Option<f64>> {
    if readers.is_empty() {
        let mut values = Vec::with_capacity(names.len());
        for name in names {
            values.push(read_value(fallback, name).await);
        }
        return values;
    }

    let mut values = vec![None; names.len()];
    for (chunk, group) in names.chunks(readers.len()).enumerate() {
        let mut reads = tokio::task::JoinSet::new();
        for (offset, (name, reader)) in group.iter().zip(&readers).enumerate() {
            let mut reader = reader.clone();
            let name = name.clone();
            reads.spawn(async move { (offset, read_value(&mut reader, &name).await) });
        }
        while let Some(joined) = reads.join_next().await {
            if let Ok((offset, value)) = joined {
                values[chunk * readers.len() + offset] = value;
            }
        }
    }
    values
}

async fn read_value(client: &mut Client, name: &str) -> Option<f64> {
    client
        .send(&ParameterValueRequest {
            name: name.to_owned(),
        })
        .await
        .ok()
        .map(|response| response.0.value)
}

// ---- Push -------------------------------------------------------------------------------

/// What one push works from, all read in the same frame.
struct Frame<'a> {
    /// Each enabled rule with its smoothed source reading.
    rules: &'a [(&'a Rule, f64)],
    /// In `add` mode, one current value per rule.
    reads: &'a [Option<f64>],
    add: bool,
    follow: f64,
}

async fn push(
    client: &mut Client,
    url: &str,
    state: &mut State,
    frame: &Frame<'_>,
    status: &Arc<Mutex<Status>>,
) -> Vec<Sent> {
    let face_seen = state.vbridger == Some(true);
    let mut reads = frame.reads.iter().copied();
    let weight = state.weight;

    let mut sent = Vec::with_capacity(frame.rules.len());
    for &(rule, smoothed) in frame.rules {
        let target = blend::target(rule, smoothed);

        if frame.add {
            // VBridger holds these parameters in "set" mode, which is exclusive, and VTS
            // rejects a whole request holding one taken parameter: owning them would also
            // block VBridger's face flag, so the fallback could never release. "add" takes
            // no ownership. VTS shows base + add, the base being VBridger's value or the
            // default, and holds each add until replaced, so read-back minus our applied
            // add is the base exactly; adding weight * (target - base) shows the same
            // weighted blend "set" gives, from wherever VBridger left the parameter.
            // Without a read the base is unknown, so VTS keeps showing the previous add.
            let Some(current) = reads.next().flatten() else {
                continue;
            };
            let applied = state.applied.get(&rule.parameter).copied().unwrap_or(0.0);
            let held = state
                .held
                .entry(rule.parameter.clone())
                .or_insert(current - applied);
            *held = blend::hold_base(*held, current - applied, face_seen, frame.follow);
            sent.push((
                rule.parameter.clone(),
                Some(current),
                weight * (target - *held),
            ));
        } else {
            sent.push((rule.parameter.clone(), None, target));
        }
    }

    if sent.is_empty() {
        return sent;
    }

    let result = client
        .send(&InjectParameterDataRequest {
            parameter_values: sent
                .iter()
                .map(|(id, _, value)| ParameterValue {
                    id: id.clone(),
                    value: *value,
                    weight: (!frame.add).then_some(weight),
                })
                .collect(),
            face_found: true,
            mode: frame.add.then(|| InjectParameterDataMode::Add.into()),
        })
        .await;

    match result {
        Ok(_) if frame.add => state
            .applied
            .extend(sent.iter().map(|(id, _, value)| (id.clone(), *value))),
        Ok(_) => {}
        Err(error) => {
            if state.error_due() {
                update(status, |status| status.error = explain(&error, url));
            }
        }
    }
    sent
}

// ---- Diagnostics ------------------------------------------------------------------------

/// Prints every parameter a plugin has added, then streams the ones added by a tracking
/// plugin so it is visible which of them stops moving when the source loses the face.
/// Exits with status 1 after printing a VTS error, so the diagnostics console that a
/// Windows launch opens holds the message until Enter is pressed either way.
pub fn dump(url: &str, token: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result: Result<(), Error> = runtime.block_on(async {
        let (mut client, _events) = connect(url, token);

        let list = client.send(&InputParameterListRequest {}).await?;
        println!("=== VTS parameter dump ===");
        println!("While this runs: cover/uncover your camera, or block/unblock the phone, twice.");
        println!("Watch which value stops changing when tracking is lost.\n");
        println!("model: {} ({})", list.model_name, list.model_id);
        println!(
            "--- plugin-added parameters ({}):",
            list.custom_parameters.len()
        );

        for parameter in &list.custom_parameters {
            println!(
                "{:<30} {:<20} {:>9.3}",
                parameter.name,
                parameter.added_by.clone().unwrap_or_default(),
                parameter.value
            );
        }

        let start = Instant::now();
        while start.elapsed() < DUMP_DURATION {
            let list = client.send(&InputParameterListRequest {}).await?;
            let watched: Vec<String> = list
                .custom_parameters
                .iter()
                .filter(|parameter| {
                    parameter
                        .added_by
                        .as_deref()
                        .is_some_and(|who| who.to_lowercase().contains("bridge"))
                })
                .map(|parameter| format!("{}={:>8.3}", parameter.name, parameter.value))
                .collect();

            let found = client
                .send(&FaceFoundRequest {})
                .await
                .is_ok_and(|response| response.found);

            println!(
                "{:>6.1}s  vts_found={found:<5} {}",
                start.elapsed().as_secs_f32(),
                watched.join("  ")
            );
            tokio::time::sleep(DUMP_INTERVAL).await;
        }
        Ok(())
    });

    match &result {
        Ok(()) => println!("\n=== done ==="),
        Err(error) => log!("\n{}", explain(error, url)),
    }
    #[cfg(windows)]
    {
        println!("Press Enter to close this window.");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
    if result.is_err() {
        std::process::exit(1);
    }
    Ok(())
}

// ---- Helpers ----------------------------------------------------------------------------

fn update(status: &Arc<Mutex<Status>>, change: impl FnOnce(&mut Status)) {
    if let Ok(mut status) = status.lock() {
        change(&mut status);
    }
}

/// A VTS error as the status line shows it: known causes in plain words, anything else
/// with its whole source chain.
fn explain(error: &Error, url: &str) -> String {
    let known = match error.to_api_error().map(|api| api.error_id) {
        Some(ErrorId::TOKEN_REQUEST_DENIED) => "Plugin access denied in VTube Studio",
        Some(ErrorId::TOKEN_REQUEST_CURRENTLY_ONGOING) => {
            "Waiting for plugin approval in VTube Studio"
        }
        Some(ErrorId::API_ACCESS_DEACTIVATED) => "VTube Studio plugin API is off",
        Some(ErrorId::INJECT_DATA_PARAM_CONTROLLED_BY_OTHER_PLUGIN) => WRONG_TRACKER,
        Some(ErrorId::INJECT_DATA_PARAM_NAME_NOT_FOUND) => "Parameter missing in VTube Studio",
        None if error.has_kind(ErrorKind::ConnectionRefused) => {
            return format!("VTube Studio not reachable ({url})");
        }
        None if error.has_kind(ErrorKind::ConnectionDropped) => "Connection to VTube Studio lost",
        _ => return format!("VTube Studio error: {}", describe(error)),
    };
    known.to_owned()
}

/// An error with its whole source chain, `: `-separated. A source that only repeats the
/// text before it (wrapped I/O errors do) is skipped.
fn describe(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        let inner_text = inner.to_string();
        if !text.ends_with(&inner_text) {
            text.push_str(": ");
            text.push_str(&inner_text);
        }
        source = inner.source();
    }
    text
}
