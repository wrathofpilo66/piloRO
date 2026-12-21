mod auto_potion;
mod best_potion;
mod body_effect;
mod combat_feel;
mod command;
mod field_objects;
mod config;
mod effect_loader;
mod emblem_web;
mod events;
mod fps_log;
mod frame_stats;
mod game_state;
mod game_updates;
mod hover;
mod input;
mod input_action;
mod loadouts;
mod journal;
mod save_notes;
mod overlay;
mod scene;
mod move_trace;
mod script;
mod sound;
mod sprite;
mod transition;
mod looks;
mod photo;
mod comfort;
mod quests;
mod split;
mod stash;
mod junk;
mod travel;
mod server_caps;
mod porter;
// rs: Play online (character select's Connect screen)
mod remote;
mod tv;
mod ui;

use config::Config;
use game_state::{CursorInput, CursorPending, GameState, cursor_type_from_hover};
use input::InputState;
use models::enums::skill_enums::SkillEnum;
use nostalre_audio::SoundManager;
use nostalre_formats::act::SpriteAnimationState;
use nostalre_formats::grf::GrfArchive;
use nostalre_game::app_state::AppState;
use nostalre_game::cursor::RenderEntry;
use nostalre_game::data_table::accessory_table::AccessoryTable;
use nostalre_game::data_table::card_illustration_table::CardIllustrationTable;
use nostalre_game::data_table::card_name_table::CardNameTable;
use nostalre_game::data_table::item_description_table::ItemDescriptionTable;
use nostalre_game::data_table::item_name_table::ItemNameTable;
use nostalre_game::data_table::item_resource_table::ItemResourceTable;
use nostalre_game::data_table::item_slot_count_table::ItemSlotCountTable;
use nostalre_game::data_table::name_table::NameTable;
use nostalre_game::data_table::skill_description_table::SkillDescriptionTable;
use nostalre_game::data_table::skill_name_table::SkillNameTable;
use nostalre_game::data_table::skill_use_level_table::SkillUseLevelTable;
use nostalre_game::effect::EffectQueue;
use nostalre_game::event::GameEvent;
use nostalre_game::map_loader;
use nostalre_game::sound::SoundQueue;
use nostalre_game::sprite_path::{HiddenRender, hidden_render};
use nostalre_network::{NetworkCommand, build_reqname_packet, network_loop};
use nostalre_renderer::effect::EffectHolder;
use nostalre_renderer::{
    EffectSpriteCache, GridSelectorRenderer, Renderer, StrEffectCache, block_on,
};
use nostalre_ui::context::UiContext;
use nostalre_ui::frame::{UiFrame, UiOutput};
use nostalre_ui::state::StateCache;
use nostalre_ui_component::account::char_create_window::CharCreateWindow;
use nostalre_ui_component::account::char_select_window::CharSelectWindow;
use nostalre_ui_component::account::login_server_list_window::{
    LoginServerEntry, LoginServerListWindow,
};
use nostalre_ui_component::account::login_window::{
    LoginFocus, LoginWindow, PASSWORD_ID, USERNAME_ID,
};
use nostalre_ui_component::account::server_list_window::ServerListWindow;
use nostalre_ui_component::game::confirm_dialog::ConfirmDialog;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowAttributes, WindowId};

const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// d37: display-paced frames: never sooner than this after the last (a surface that doesn't block, such as a hidden
/// window, would otherwise spin)
const MIN_FRAME_INTERVAL: Duration = Duration::from_micros(4_000);

/// d37d: display pacing at an even divisor of the screen's refresh. Frames that sometimes miss a refresh show for one
/// refresh, then two, in no order (a playtester's 144 Hz screen: 73-122 fps, frame_max ~14.5 ms): an uneven walk. When over
/// 15% of a second's frames take longer than 1.5 refreshes, frames go to every second refresh (72 fps on 144 Hz),
/// evenly; every 10 s one second tries the full rate again. `NOSTALRE_FRAME_DIVISOR=1|2` fixes it
#[derive(Default)]
struct Cadence {
    divisor: u32,
    refresh: Option<Duration>,
    refresh_checked: Option<Instant>,
    second: Option<Instant>,
    frames: u32,
    slow: u32,
    since_change: Option<Instant>,
    probing: bool,
    /// seconds in a row with too many missed refreshes
    bad_seconds: u32,
    /// perf54: frames not judged until then (a new surface's first frames)
    grace_until: Option<Instant>,
    /// hf: Frame rate 60 or 30: the refreshes a frame always takes (no halving decision)
    capped: Option<u32>,
}

impl Cadence {
    fn fixed() -> Option<u32> {
        static FIXED: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        *FIXED.get_or_init(|| std::env::var("NOSTALRE_FRAME_DIVISOR").ok().and_then(|v| v.parse().ok()).filter(|d| (1..=4).contains(d)))
    }

    fn divisor(&self) -> u32 {
        Self::fixed().or(self.capped).unwrap_or(self.divisor.max(1))
    }

    /// hf: the share of a second's frames that may miss a refresh before Auto halves the rate: on a 120 Hz iPhone 5%
    /// (6 frames a second shown twice is a visible judder; a steady 60 looks smoother than 100-115 uneven), else 15%
    fn miss_limit(refresh: Duration) -> f32 {
        if cfg!(target_os = "ios") && refresh < Duration::from_millis(10) { 0.05 } else { 0.15 }
    }

    /// One frame's interval: the second's tally, and once a second the divisor's decision
    fn frame(&mut self, now: Instant, interval: Duration) {
        let Some(refresh) = self.refresh else { return };
        if self.grace_until.is_some_and(|t| now < t) {
            return;
        }
        self.frames += 1;
        // a refresh missed: over 1.15 slots, under 4 (a longer stall is a load, not the cadence)
        let slot = refresh * self.divisor().max(1);
        if interval > slot + refresh * 3 / 20 && interval < slot * 4 {
            self.slow += 1;
        }
        let second = *self.second.get_or_insert(now);
        if now.duration_since(second) < Duration::from_secs(1) {
            return;
        }
        let missed = self.slow as f32 / self.frames.max(1) as f32;
        let since = self.since_change.map_or(Duration::MAX, |t| now.duration_since(t));
        let old = self.divisor();
        if Self::fixed().is_none() && self.capped.is_none() {
            let limit = Self::miss_limit(refresh);
            self.bad_seconds = if missed > limit { self.bad_seconds + 1 } else { 0 };
            // two bad seconds in a row (a probe's one second is enough)
            // d38: never back up (playtest, d37d: the 10 s probe at 144 failed every time and was the chop): a screen
            // that misses at the full rate two seconds running goes to half and stays there
            // perf54: only where half the rate is still smooth (50 fps and up: a 100 Hz+ screen). On the phone (iOS
            // shows the layer at 60 at most) half was 30 fps for the rest of the session after any two heavy seconds
            // (a turn upright and back, the TV plugged in: a playtester's d54 "choppy in every mode until a restart")
            if self.divisor <= 1 && missed > limit && self.bad_seconds >= 2 && halving_keeps_smooth(refresh) {
                self.divisor = 2;
            }
            if self.divisor == 0 {
                self.divisor = 1;
            }
            let _ = since;
        }
        if self.divisor() != old {
            self.since_change = Some(now);
            tracing::info!(
                "frames: every {} refresh(es) of {:.1} ms ({:.0} fps; {:.0}% of the last second's frames missed a refresh)",
                self.divisor(),
                refresh.as_secs_f32() * 1000.0,
                1.0 / (refresh.as_secs_f32() * self.divisor() as f32),
                missed * 100.0
            );
        }
        self.second = Some(now);
        self.frames = 0;
        self.slow = 0;
    }
}

/// hf: Frame rate 60 or 30 on a `mhz` screen: the refreshes each frame takes (None: Auto)
/// mf: 120 is d57e's Auto under its plain name: the screen's full rate, judged (halved to a steady 60 when it keeps
/// missing); 60 and 30 fixed
/// hz: the most refreshes that still make `cap` or more (a 90 Hz screen at 60: every refresh, 90 fps; rounding gave
/// every second, 45); a 59.94 Hz screen still counts as 60
fn cap_divisor(mhz: u32, cap: u32) -> Option<u32> {
    (cap > 0 && cap < 120).then(|| ((mhz as f32 / 1000.0 / cap as f32 + 0.05).floor() as u32).max(1))
}

/// hz: frames paced by the screen: `display_paced` or, on a computer or the Deck, Frame rate Max (the screen's full
/// rate; the 60 fps timer otherwise)
fn paced_by_display(cap: u32) -> bool {
    display_paced() || (cap == 120 && !cfg!(any(target_os = "ios", target_os = "android")))
}

/// hf: the host's frame-rate request (iOS: a display link's preferredFrameRateRange), called with each new rate
static FRAME_RATE_HOOK: std::sync::OnceLock<fn(u32)> = std::sync::OnceLock::new();

/// hf: the iOS host, before `run`: how to ask the screen for a frame rate
pub fn set_frame_rate_hook(hook: fn(u32)) {
    let _ = FRAME_RATE_HOOK.set(hook);
}

/// perf54: frames at every second refresh are still 50 fps or more (a 100 Hz screen and up)
fn halving_keeps_smooth(refresh: Duration) -> bool {
    refresh * 2 <= Duration::from_millis(20)
}

impl Cadence {
    /// perf54: the surface changed (a resize or turn, onto the TV or back): what the old one's frames said is
    /// forgotten and the screen's refresh read again at once (its divisor from the screen alone, as at launch); the
    /// first two seconds on the new surface are not judged (its first frames are slow by nature)
    fn surface_changed(&mut self, now: Instant) {
        *self = Self { since_change: Some(now), grace_until: Some(now + Duration::from_secs(2)), ..Self::default() };
    }
}

impl App {
    /// perf54: the surface drawn on changed (resized, turned, onto the TV or back): the frame cadence starts over
    pub(crate) fn cadence_surface_changed(&mut self) {
        self.cadence.surface_changed(Instant::now());
    }
}

#[cfg(test)]
mod cadence_tests {
    use super::*;

    /// `secs` seconds of frames `interval` apart from `t`, each through the cadence
    fn run(c: &mut Cadence, t: &mut Instant, interval: Duration, secs: u32) {
        for _ in 0..(Duration::from_secs(secs.into()).as_micros() / interval.as_micros()) {
            *t += interval;
            c.frame(*t, interval);
        }
    }

    fn at(hz: f64) -> Cadence {
        Cadence { refresh: Some(Duration::from_secs_f64(1.0 / hz)), divisor: if hz >= 110.0 { 2 } else { 1 }, ..Cadence::default() }
    }

    #[test]
    fn a_60_hz_phone_never_halves_after_heavy_seconds() {
        let (mut c, mut t) = (at(60.0), Instant::now());
        run(&mut c, &mut t, Duration::from_millis(17), 2);
        run(&mut c, &mut t, Duration::from_millis(30), 4); // a turn upright, the TV plugged in
        run(&mut c, &mut t, Duration::from_millis(17), 2);
        assert_eq!(c.divisor(), 1);
    }

    #[test]
    fn a_100_hz_screen_still_halves_when_it_keeps_missing() {
        let (mut c, mut t) = (at(100.0), Instant::now());
        run(&mut c, &mut t, Duration::from_millis(14), 4);
        assert_eq!(c.divisor(), 2);
    }

    /// mA-4: a ProMotion iPhone starts at its full 120 (divisor 1) and, missing refreshes, halves to 60 (still
    /// smooth), never further
    #[test]
    fn a_120_hz_phone_runs_at_120_and_halves_to_60_only_when_it_keeps_missing() {
        let mut c = Cadence { refresh: Some(Duration::from_secs_f64(1.0 / 120.0)), divisor: 1, ..Cadence::default() };
        let mut t = Instant::now();
        run(&mut c, &mut t, Duration::from_micros(8_333), 3);
        assert_eq!(c.divisor(), 1, "smooth at 120");
        run(&mut c, &mut t, Duration::from_millis(12), 3);
        assert_eq!(c.divisor(), 2, "60 fps is 50 and up: halving allowed");
        run(&mut c, &mut t, Duration::from_millis(30), 4);
        assert_eq!(c.divisor(), 2, "never below 60");
    }

    /// hf: Frame rate 60 / 30 take a fixed number of refreshes (never judged); Auto on a 120 Hz iPhone halves to a
    /// steady 60 after two seconds with over 5% of frames late (15% elsewhere)
    #[test]
    fn a_frame_cap_fixes_the_refreshes_and_auto_halves_on_fewer_misses_at_120() {
        assert_eq!(cap_divisor(60_000, 30), Some(2));
        assert_eq!(cap_divisor(60_000, 60), Some(1));
        assert_eq!(cap_divisor(120_000, 60), Some(2));
        assert_eq!(cap_divisor(120_000, 30), Some(4));
        // hz: a 90 Hz screen at 60 takes every refresh (not every second: 45); 144 at 60: every second (72)
        assert_eq!(cap_divisor(90_000, 60), Some(1));
        assert_eq!(cap_divisor(90_000, 30), Some(3));
        assert_eq!(cap_divisor(144_000, 60), Some(2));
        assert_eq!(cap_divisor(59_940, 60), Some(1));
        assert_eq!(cap_divisor(59_940, 30), Some(2));
        assert_eq!(cap_divisor(119_880, 60), Some(2));
        assert_eq!(cap_divisor(120_000, 0), None);
        // mf: 120 is the full rate, judged (d57e's Auto)
        assert_eq!(cap_divisor(120_000, 120), None);
        let mut c = Cadence { refresh: Some(Duration::from_secs_f64(1.0 / 60.0)), divisor: 1, capped: Some(2), ..Cadence::default() };
        let mut t = Instant::now();
        run(&mut c, &mut t, Duration::from_millis(40), 3);
        assert_eq!(c.divisor(), 2, "30: two refreshes, whatever the frames do");
        // 120 Hz, one frame in twelve (8%) late
        let mut c = Cadence { refresh: Some(Duration::from_secs_f64(1.0 / 120.0)), divisor: 1, ..Cadence::default() };
        let mut t = Instant::now();
        for _ in 0..30 {
            run(&mut c, &mut t, Duration::from_micros(8_333), 0);
            for i in 0..12 {
                t += if i == 0 { Duration::from_micros(16_000) } else { Duration::from_micros(8_333) };
                c.frame(t, if i == 0 { Duration::from_micros(16_000) } else { Duration::from_micros(8_333) });
            }
        }
        let expect = if cfg!(target_os = "ios") { 2 } else { 1 };
        assert_eq!(c.divisor(), expect, "8% late: halved on iOS only");
        assert_eq!(Cadence::miss_limit(Duration::from_millis(16)), 0.15);
    }

    #[test]
    fn the_battery_setting_caps_a_promotion_screen_at_60() {
        PROMOTION.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(ios_refresh_cap_mhz(false), 120_000);
        assert_eq!(ios_refresh_cap_mhz(true), 60_000);
        PROMOTION.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(ios_refresh_cap_mhz(false), 60_000);
    }

    #[test]
    fn a_new_surface_forgets_the_halving_and_its_first_seconds_are_not_judged() {
        let (mut c, mut t) = (at(100.0), Instant::now());
        run(&mut c, &mut t, Duration::from_millis(14), 4);
        assert_eq!(c.divisor(), 2);
        c.surface_changed(t);
        assert_eq!(c.refresh, None, "the refresh is read again (its divisor from the screen alone)");
        c.refresh = Some(Duration::from_millis(10));
        run(&mut c, &mut t, Duration::from_millis(14), 2);
        assert_eq!(c.divisor(), 1, "the grace's frames do not count");
        run(&mut c, &mut t, Duration::from_millis(10), 3);
        assert_eq!(c.divisor(), 1);
    }
}

/// hf: the rate `cadence` paces frames at (fps)
fn paced_fps(cadence: &Cadence) -> Option<u32> {
    cadence.refresh.map(|r| (1.0 / (r.as_secs_f64() * cadence.divisor() as f64)).round() as u32)
}

/// hf: Render resolution's setting as the renderer takes it: (scale, the most lines). Auto (0) on iOS: the world at
/// most 1080 lines (the glasses' and a TV's: a phone's 1206-1320 line screen does ~1.5x the pixels at native);
/// elsewhere native
pub(crate) fn render_scale_setting(setting: f32) -> (f32, Option<u32>) {
    if setting > 0.0 {
        (setting.clamp(0.25, 1.0), None)
    } else if cfg!(any(target_os = "ios", target_os = "android")) {
        // and: an Android phone's 1080-1440 line screen as an iPhone's
        (1.0, Some(AUTO_WORLD_LINES))
    } else {
        (1.0, None)
    }
}

/// hf: Render resolution Auto's lines on iOS
pub(crate) const AUTO_WORLD_LINES: u32 = 1080;

impl App {
    /// hf: the rate frames are paced at (fps), when the display paces them
    pub(crate) fn paced_fps(&self) -> Option<u32> {
        paced_fps(&self.cadence)
    }

    /// hf: Settings › Graphics › Render resolution changed
    pub(crate) fn apply_render_scale(&mut self) {
        let (scale, cap) = render_scale_setting(self.config.render_scale);
        if let Some(r) = &mut self.renderer {
            r.set_world_scale(scale, cap);
        }
    }
}

/// mA-4: the iOS host: Info.plist has CADisableMinimumFrameDurationOnPhone (iOS shows the layer above 60 fps on a
/// ProMotion screen)
static PROMOTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// mA-4: the iOS host, before `run`: the app may draw above 60 fps (`available`: Info.plist's
/// CADisableMinimumFrameDurationOnPhone and a screen of over 60 Hz). Settings › Display shows Frame rate
pub fn set_promotion(available: bool) {
    PROMOTION.store(available, std::sync::atomic::Ordering::Relaxed);
    nostalre_ui_component::menu::set_high_refresh_available(available);
    tracing::info!("frames: ProMotion {}", if available { "available (up to 120 fps)" } else { "not available (60 fps at most)" });
}

/// mA-4: the highest refresh (mHz) iOS shows the layer at: 60 without ProMotion or with Frame rate 60 (battery)
fn ios_refresh_cap_mhz(battery_60: bool) -> u32 {
    if PROMOTION.load(std::sync::atomic::Ordering::Relaxed) && !battery_60 { 120_000 } else { 60_000 }
}

/// d37: frames paced by the display (each redraw asked for at once; the vsync'd present holds the loop to the
/// screen's refresh) instead of a 16.667 ms timer. The timer's frames came every 17.3-17.4 ms (it is restarted from
/// the wake-up, so it drifts to ~57.5 fps): on a 60 Hz screen one frame in ~23 is shown twice, on the Mac's 144 Hz
/// one each frame stays 2 or 3 refreshes in turn: the walk judders. `NOSTALRE_FRAME_PACING=display|timer`; the
/// default is the display in the move lab (NOSTALRE_MOVE_PROTO=1), the timer otherwise (unchanged)
fn display_paced() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // d38: the default: the display on iOS, the Mac and Windows (handheld profile: Fifo, so the present waits for the
        // refresh); a drift-free 60 fps timer elsewhere (the Deck: 60 Hz LCD or 90 Hz OLED, kept at 60)
        let on = match std::env::var("NOSTALRE_FRAME_PACING").as_deref() {
            Ok("display") | Ok("vsync") => true,
            Ok("timer") => false,
            _ => nostalre_resources::platform::handheld() && cfg!(any(target_os = "ios", target_os = "macos", target_os = "windows")),
        };
        tracing::info!("frames: paced by the {}", if on { "display" } else { "60 fps timer (drift-free)" });
        on
    })
}

struct GameChannel {
    cmd_tx: Option<mpsc::UnboundedSender<NetworkCommand>>,
    event_rx: Option<mpsc::UnboundedReceiver<GameEvent>>,
    /// d37c: test only (NOSTALRE_NET_JITTER_MS): events held back a random 0..N ms each, in order
    held: std::collections::VecDeque<(Instant, GameEvent)>,
    jitter_seed: u64,
    /// The emblem worker (`emblem_web`); its results come back among the network's events.
    emblem_jobs: Option<std::sync::mpsc::Sender<emblem_web::EmblemJob>>,
}

impl GameChannel {
    fn new() -> Self {
        Self {
            cmd_tx: None,
            event_rx: None,
            held: std::collections::VecDeque::new(),
            jitter_seed: 0x9e37_79b9_7f4a_7c15,
            emblem_jobs: None,
        }
    }

    /// Whether the worker took `job` (false without one: use the map server).
    fn queue_emblem_job(&self, job: emblem_web::EmblemJob) -> bool {
        self.emblem_jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok())
    }

    fn send_packet(&self, packet: Vec<u8>) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(NetworkCommand::SendPacket(packet));
        }
    }

    fn send_cmd(&self, cmd: NetworkCommand) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
    }

    fn drain_events(&mut self) -> Vec<GameEvent> {
        let fresh: Vec<GameEvent> = self
            .event_rx
            .as_mut()
            .map(|rx| std::iter::from_fn(|| rx.try_recv().ok()).collect())
            .unwrap_or_default();
        // d37c: NOSTALRE_NET_JITTER_MS=N (testing the move lab against a laggy server): each event is held back a
        // random 0..N ms, never overtaking an earlier one (as TCP delivers)
        static JITTER: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let jitter = *JITTER.get_or_init(|| {
            let ms = std::env::var("NOSTALRE_NET_JITTER_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
            if ms > 0 {
                tracing::warn!("net: TEST jitter: server events held back 0..{ms} ms");
            }
            ms
        });
        if jitter == 0 && self.held.is_empty() {
            return fresh;
        }
        let now = Instant::now();
        for event in fresh {
            self.jitter_seed ^= self.jitter_seed << 13;
            self.jitter_seed ^= self.jitter_seed >> 7;
            self.jitter_seed ^= self.jitter_seed << 17;
            let mut at = now + Duration::from_millis(self.jitter_seed % (jitter + 1));
            if let Some((last, _)) = self.held.back() {
                at = at.max(*last);
            }
            self.held.push_back((at, event));
        }
        let mut out = Vec::new();
        while self.held.front().is_some_and(|(at, _)| *at <= now) {
            out.push(self.held.pop_front().unwrap().1);
        }
        out
    }
}

struct App {
    config: Config,
    touch_mouse: input::touch::TouchMouse,
    gamepad: input::gamepad::Gamepad,
    /// d22: TV mode (tv.rs)
    tv: tv::TvMode,
    /// d27: the map change's fade and area banner (transition.rs)
    transition: transition::Transition,
    /// mG: combat feel's hit-stop, shake and boss warnings (combat_feel.rs)
    feel: combat_feel::FeelState,
    /// au: auto-potion (auto_potion.rs)
    auto_potion: auto_potion::AutoPotionState,
    /// sv: the storage's batch moves (Stash, Take all, Restock), one at a time
    stash_queue: stash::StashQueue,
    /// d29: the quest tracker's quest and whether it is open (quests.rs)
    quest_track: quests::TrackerState,
    /// sx: the memorial dungeon (instance) the server told of: the HUD's strip, its warnings
    instance: nostalre_game::instance::Instance,
    /// sx: the server db's achievement titles were added to the title tables
    stock_titles_filled: bool,
    /// fm: the last talk sent and whether anything answered it (field_objects.rs)
    talk_watch: field_objects::Watch,
    /// fx3 (rv3 F3): the NPC last talked to, its cell and when (a twin on its cell gets the talk)
    twin_talk: Option<(u32, (u16, u16), f32)>,
    /// d60d: the last talk sent (NPC, when) and the NPC a "busy" answer already re-sent a talk to (once)
    last_talk: Option<(u32, f32)>,
    busy_retried: Option<(u32, f32)>,
    /// nc: saves and cloud syncs as chat lines (save_notes.rs)
    save_watch: nostalre_game::save_status::SaveWatch,
    /// mD: "take me there" (travel.rs)
    travel: travel::TravelState,
    /// sr: what the server has (the capability handshake, server_caps.rs)
    server_caps: nostalre_game::server_caps::ServerCaps,
    /// qs: the last request to store, cart or drop an item, for the server's refusal line (item_refusal.rs)
    last_item_move: Option<nostalre_game::item_refusal::ItemMove>,
    /// sr: the rules' values last copied to the tables (nostalre_game::server_caps::set_rule_values)
    rules_mirrored: Option<std::collections::HashMap<String, i32>>,
    /// pk: the porter (porter.rs): away or at hand, and asked for its state once per session
    porter: nostalre_game::porter::Porter,
    porter_asked: bool,
    /// jx: the server's drop-rate rules when the Journal last asked for its rates (a change asks again)
    journal_rates: Option<Vec<Option<i32>>>,
    /// d36: the movement spike's lab (NOSTALRE_MOVE_PROTO=1)
    pub(crate) lab: crate::input::gamepad::move_lab::MoveLab,
    /// d29: photo mode (photo.rs) and what its controls asked this frame
    photo: Option<photo::PhotoMode>,
    photo_ui: (bool, bool),
    /// d29: a dropped connection is being made again (a silent login back into the same character and place): the
    /// try's time and how many so far
    reconnecting: bool,
    reconnect_due: Option<Instant>,
    reconnect_tries: u32,
    /// d28: the last pointer input was a real mouse or trackpad (the Deck's): the cursor is drawn; and the depth of
    /// synthetic pointer events being handled (a finger's, a controller's), which are not one
    real_mouse: bool,
    synthetic_input: u32,
    /// d40: the pointer's last place (a real mouse only once it moves from there)
    last_pointer: Option<(f64, f64)>,
    /// Between suspended and resumed: no surface to draw on.
    suspended: bool,
    saved_window_positions: HashMap<u32, [f32; 2]>,
    window_state_restored: bool,
    renderer: Option<Renderer>,
    effect_sprites: EffectSpriteCache,
    str_effects: StrEffectCache,
    effect_loader: effect_loader::EffectLoader,
    effect_holder: EffectHolder,
    effect_queue: EffectQueue,
    map_fog: Option<nostalre_formats::fog_table::FogEntry>,
    grf: Option<std::sync::Arc<GrfArchive>>,
    /// The install's Equipment Attributes scripts in their Lua state, loaded on the window's first opening; none
    /// without them
    equipment_properties: Option<nostalre_game::equipment_properties::EquipmentProperties>,
    equipment_properties_tried: bool,
    gr2_loader: Option<sprite::gr2_loader::Gr2Loader>,
    input: InputState,
    ui_context: Option<UiContext>,
    ui_state_cache: StateCache,
    login_window: LoginWindow,
    account_dialog: ConfirmDialog,
    login_server_list_window: Option<LoginServerListWindow>,
    selected_login_server: usize,
    /// rs: Play online: the Connect screen and the remote session
    remote: remote::Remote,
    /// `rathena_table::PACKETVER`, handed to the packet crate's builders
    active_packetver: u32,
    server_list_window: Option<ServerListWindow>,
    char_select_window: Option<CharSelectWindow>,
    char_create_window: Option<CharCreateWindow>,
    /// Ragnarok Solo's hub chose the character: login, server and character select run by themselves behind
    /// `account::draw_entering` until the map loads, or until one of them fails and its window is needed after all
    solo_entering: bool,
    /// fx3 (N6): the next New character is the first launch's (this device's account had no character)
    first_character: bool,
    /// fx3 (L1): the title screen was passed (started, or never wanted: a script, the hub's character, the game)
    title_done: bool,
    /// fx3 (L1): when the player started (UI seconds), for the art's fade off the screen behind
    title_started: Option<f32>,
    /// fe: the game files could not be opened (a fresh install before its game folder was copied): the screen
    /// says what to copy where, and there is no login
    game_files_missing: bool,
    /// fe: the window sizes the surface has had (iOS: winit's 1024x768-point default first, then the scene's)
    pub(crate) surface_sizes: u32,
    /// A character select the char server answered with no map server up (just started with the app): asked again
    /// when due, `(due, slot, tries left)`; no due time while the asked-again one waits for its answer
    select_retry: Option<(Option<Instant>, u8, u8)>,
    account_background: Option<String>,
    account_anims: HashMap<u32, SpriteAnimationState>,
    /// iOS HUD: the status card's portrait, the player's head built once per look (scene/portrait.rs)
    hud_portrait: scene::portrait::PortraitCache,
    /// ul: the mercenary's head in its sheet's medallion
    merc_portrait: scene::portrait::PortraitCache,
    char_create_built_appearance: Option<(u16, u16, u16, u8)>,
    /// The look the stylist's preview sprite was last built with
    stylist_built_look: Option<nostalre_game::stylist::StyleLook>,
    roulette_act: Option<nostalre_formats::act::ActFile>,
    roulette_textures: Option<nostalre_renderer::SpriteTextures>,
    channel: GameChannel,
    game: GameState,
    windows: ui::Windows,
    sound: SoundManager,
    sound_queue: SoundQueue,
    bgm_table: HashMap<String, String>,
    sfx_rng: u32,
    start_time: Instant,
    last_frame_instant: Instant,
    /// d37d: the last frame's own work (microseconds, less the swapchain wait)
    frame_work_us: u64,
    /// d37d: display pacing at an even divisor of the refresh (`Cadence`)
    cadence: Cadence,
    /// d38: the map server is on loopback (the embedded one): the direction walk (mode B) can be used
    map_on_loopback: bool,
    last_frame_delta: f32,
    fps_smoothed: f32,
    /// hf: the frame-rate overlay's seconds
    frame_stats: frame_stats::FrameStats,
    /// hf: the frame rate last asked of the host (its display link)
    hinted_hz: u32,
    fps_log: fps_log::FpsLog,
    /// NOSTALRE_SCRIPT: steps run on their own once in game (desktop test runs).
    script: Option<script::Script>,
    /// iOS: the on-screen keyboard (input/ios_keyboard.rs)
    ios_keyboard: input::ios_keyboard::IosKeyboard,
    /// kb: which keyboard shows it (iOS's, the controller's glass one) and the glass one's keys (input/text_entry.rs)
    text_entry: input::text_entry::TextEntry,
    /// iOS: a finger held still on the UI (when, where, whether it already counted as a right click)
    ios_long_press: Option<(Instant, f32, f32, bool)>,
    /// NOSTALRE_TRACE: the camera's distance last logged
    trace_zoom: f32,
    /// iOS: when the game entered a map, until the textures loaded and failed are logged (15 s later)
    ios_art_report: Option<Instant>,
    next_frame: Instant,
    /// GameEvents produced by raw keyboard handling (skill-bar / emotion hotkeys),
    /// drained into `handle_ui_events` on the next redraw.
    pending_events: Vec<GameEvent>,
    /// When `config.json` is to be written (`save_config_soon`)
    config_save_due: Option<Instant>,
    window_focused: bool,
    profiler: nostalre_profiling::Profiler,
    /// Window must be dropped last
    window: Option<Arc<Window>>,
}

impl App {
    fn new(config: Config) -> Self {
        let saved_window_positions = config
            .window_state
            .iter()
            .map(|(&id, entry)| (id, entry.position))
            .collect();
        let mut game = GameState::new();
        let mut windows = ui::Windows::new();
        windows.sound_options.set_values(config.sound());
        windows
            .escape
            .set_excluded(&config.custom.window.exclude_close_via_esc);
        windows.item_info_window.wrap_title = config.custom.window.wrap_item_info_title;
        windows.hud.layout = config.hud_layout;
        // a handheld's screen, or a desktop checking them (NOSTALRE_TOUCH_CONTROLS=1)
        windows.hud.touch_controls = cfg!(target_os = "android")
            || std::env::var("NOSTALRE_TOUCH_CONTROLS").is_ok_and(|v| v == "1");
        // iOS: the HUD of design/concepts-v1 (hud/mobile.rs); NOSTALRE_OLD_HUD=1 keeps d10's
        windows.hud.mobile = nostalre_resources::platform::handheld() && !script::flag("NOSTALRE_OLD_HUD");
        windows.hud.rail.open = config.ios_hud_rail_open;
        // sim scripts start from a known rail: NOSTALRE_HUD_RAIL=closed|open (the saved state otherwise)
        match std::env::var("NOSTALRE_HUD_RAIL").as_deref() {
            Ok("closed") => windows.hud.rail.open = false,
            Ok("open") => windows.hud.rail.open = true,
            _ => {}
        }
        windows.hud.map_collapsed = config.ios_hud_map_collapsed;
        windows.hud.map_clear = config.ios_hud_map_clear;
        // and from a known map: NOSTALRE_HUD_MAP=shown|collapsed (the saved state otherwise)
        match std::env::var("NOSTALRE_HUD_MAP").as_deref() {
            Ok("shown") => windows.hud.map_collapsed = false,
            Ok("collapsed") => windows.hud.map_collapsed = true,
            _ => {}
        }
        windows.menu.set_key_labels(&config.keybindings);
        game.prefs.self_config.refuse_party_invite = config.refuse_party_invite;
        let mut effect_queue = EffectQueue::new();
        effect_queue.set_effects_enabled(config.show_skill_effects);
        let mut sound =
            SoundManager::new(config.effective_bgm_volume(), config.effective_sfx_volume());
        sound.set_stereo(config.custom.sound.stereo);
        Self {
            // iOS: a drag on the world turns the camera (input/touch.rs); Android keeps the plain touch mouse
            touch_mouse: input::touch::TouchMouse::new(nostalre_resources::platform::handheld()),
            gamepad: Default::default(),
            tv: Default::default(),
            transition: Default::default(),
            feel: Default::default(),
            auto_potion: Default::default(),
            stash_queue: Default::default(),
            real_mouse: false,
            last_pointer: None,
            photo: None,
            quest_track: Default::default(),
            instance: Default::default(),
            stock_titles_filled: false,
            talk_watch: Default::default(),
            twin_talk: None,
            last_talk: None,
            busy_retried: None,
            save_watch: Default::default(),
            travel: Default::default(),
            server_caps: Default::default(),
            last_item_move: None,
            rules_mirrored: None,
            porter: Default::default(),
            porter_asked: false,
            journal_rates: None,
            lab: Default::default(),
            photo_ui: (false, false),
            reconnecting: false,
            reconnect_due: None,
            reconnect_tries: 0,
            synthetic_input: 0,
            suspended: false,
            config,
            saved_window_positions,
            window_state_restored: false,
            window: None,
            renderer: None,
            effect_sprites: EffectSpriteCache::new(),
            str_effects: StrEffectCache::new(),
            effect_loader: effect_loader::EffectLoader::new(),
            effect_holder: EffectHolder::new(),
            effect_queue,
            map_fog: None,
            grf: None,
            equipment_properties: None,
            equipment_properties_tried: false,
            gr2_loader: None,
            input: InputState::new(),
            ui_context: None,
            ui_state_cache: StateCache::new(),
            login_window: LoginWindow::new(),
            account_dialog: ConfirmDialog::new(),
            login_server_list_window: None,
            selected_login_server: 0,
            remote: Default::default(),
            active_packetver: nostalre_network::rathena_table::PACKETVER,
            server_list_window: None,
            char_select_window: None,
            char_create_window: None,
            solo_entering: false,
            first_character: false,
            // a sim script goes straight on unless it asks for the title (NOSTALRE_TITLE=1)
            title_done: std::env::var_os("NOSTALRE_SCRIPT").is_some() && !script::flag("NOSTALRE_TITLE"),
            title_started: None,
            game_files_missing: false,
            surface_sizes: 0,
            select_retry: None,
            account_background: None,
            account_anims: HashMap::new(),
            hud_portrait: Default::default(),
            merc_portrait: Default::default(),
            char_create_built_appearance: None,
            stylist_built_look: None,
            roulette_act: None,
            roulette_textures: None,
            channel: GameChannel::new(),
            game,
            windows,
            sound,
            sound_queue: SoundQueue::new(),
            bgm_table: HashMap::new(),
            sfx_rng: 0x1234_5678,
            start_time: Instant::now(),
            last_frame_instant: Instant::now(),
            frame_work_us: 0,
            cadence: Cadence::default(),
            map_on_loopback: false,
            last_frame_delta: 0.0,
            fps_smoothed: 0.0,
            frame_stats: frame_stats::FrameStats::default(),
            hinted_hz: 0,
            fps_log: fps_log::FpsLog::from_env(),
            script: script::Script::from_env(),
            ios_keyboard: Default::default(),
            text_entry: Default::default(),
            ios_long_press: None,
            trace_zoom: 0.0,
            ios_art_report: None,
            next_frame: Instant::now(),
            pending_events: Vec::new(),
            config_save_due: None,
            window_focused: true,
            profiler: nostalre_profiling::Profiler::default(),
        }
    }

    /// Show the connection-server selection screen when more than one server is
    /// configured; otherwise go straight to the login screen with the sole server.
    fn setup_initial_screen(&mut self) {
        self.select_login_server(0);
        if self.game_files_missing {
            // fe: no login into a world with no art; build_ui shows what to copy where
            tracing::warn!("game files missing: showing where to copy them, no login");
            self.game.session.app_state = AppState::Login;
            return;
        }
        // rs: the game was left on a remote server: the Connect screen again (the iOS host started no servers)
        if self.config.remote_resume && !cfg!(target_os = "android") {
            tracing::info!("play online: the last session was on a remote server: the Connect screen");
            self.open_remote_screen();
            return;
        }
        if self.config.login_servers.len() <= 1 {
            self.game.session.app_state = AppState::Login;
            if let Some(solo) = &self.config.solo {
                self.solo_entering = solo.char_id.is_some();
                self.pending_events.push(GameEvent::RequestLogin {
                    username: solo.username.clone(),
                    password: solo.password.clone(),
                });
            }
            return;
        }
        let entries = self
            .config
            .login_servers
            .iter()
            .map(|s| LoginServerEntry {
                name: s.name.clone(),
                detail: format!("{}:{}", s.host, s.port),
            })
            .collect();
        let mut win = LoginServerListWindow::new(entries);
        if let (Some(grf), Some(renderer)) = (&self.grf, &mut self.renderer) {
            events::preload_window(&mut win, renderer, grf);
        }
        self.login_server_list_window = Some(win);
        self.game.session.app_state = AppState::LoginServerSelect;
    }

    /// Adopt the connection server at `index`
    fn select_login_server(&mut self, index: usize) {
        if index < self.config.login_servers.len() {
            self.selected_login_server = index;
        }
    }

    fn load_map(&mut self, map_name: &str) {
        tracing::info!("load_map: entering world '{}'", map_name);
        if let Some(renderer) = &self.renderer {
            let _ = crate::nostalre_renderer::sprite::set_filtering(
                self.config.custom.filtering.sprites,
            );
        }
        let grf = match &self.grf {
            Some(g) => g,
            None => return,
        };

        let t0 = Instant::now();
        let (map_data, mut files) = match self.transition.take_prefetched(map_name) {
            Some((data, files)) => (Some(data), Some(files)),
            None => (map_loader::load_map_data(grf, map_name), None),
        };
        let map_data = match map_data {
            Some(d) => d,
            None => {
                self.windows.map_missing_window.show(map_name.to_string());
                self.game.session.map_signs.clear();
                return;
            }
        };

        self.windows.map_missing_window.hide();
        self.game.session.map_coords = map_data.coordinates;
        let ground_sampler = map_data
            .gat
            .as_ref()
            .zip(map_data.coordinates.as_ref())
            .map(|(gat, coords)| nostalre_game::map_cloud::ground_sampler(gat, coords));
        self.game.session.gat = map_data.gat;
        self.game.session.actor_lightmap = map_data.actor_lightmap;
        let was_indoor = self.game.session.camera_locked;
        self.game.session.camera_locked = map_data.indoor;
        if let Some(renderer) = &mut self.renderer {
            let [r, g, b] =
                nostalre_game::data_table::map_cloud_table::map_background_color(map_name)
                    .unwrap_or([0.0, 0.0, 0.0]);
            renderer.clear_color = nostalre_renderer::wgpu::Color {
                r: r as f64,
                g: g as f64,
                b: b as f64,
                a: 1.0,
            };
            let leaving = renderer.camera.saved_view();
            if was_indoor {
                self.game.session.saved_camera_indoor = leaving;
            } else {
                self.game.session.saved_camera_outdoor = leaving;
            }
            let restore = if map_data.indoor {
                self.game.session.saved_camera_indoor
            } else {
                self.game.session.saved_camera_outdoor
            };
            renderer.camera.on_map_enter(map_data.indoor, restore);
        }
        self.game
            .schedulers
            .ambient_effects
            .clear(&mut self.effect_queue);
        self.game.schedulers.ambient_effects =
            nostalre_game::effects::AmbientEffectScheduler::from_rsw(&map_data.rsw, &map_data.gnd);
        self.game.schedulers.map_cloud.clear(&mut self.effect_queue);
        self.game.schedulers.map_cloud.set_map(map_name);
        self.effect_holder.set_ground_sampler(ground_sampler);
        self.game.schedulers.ambient_sounds =
            nostalre_game::sound::ambient::AmbientSoundScheduler::from_rsw(
                &map_data.rsw,
                &map_data.gnd,
            );
        self.game.schedulers.repeat_sounds.clear();

        self.game.schedulers.day_night.on_map_loaded(
            map_data.rsw.light.diffuse.unwrap_or([1.0, 1.0, 1.0]),
            map_data.rsw.light.ambient.unwrap_or([0.3, 0.3, 0.3]),
        );

        let rsw_key = map_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(map_name)
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(map_name)
            .to_ascii_lowercase();
        let bgm_track = self.bgm_table.get(&format!("{rsw_key}.rsw")).cloned();

        let (mut spr_paths, mut str_names) =
            nostalre_game::effects::ambient_effect_assets(&map_data.rsw);

        self.map_fog = map_data.fog;
        let t_data = t0.elapsed().as_millis();

        if let Some(renderer) = &mut self.renderer {
            let fog = if self.config.fog { map_data.fog } else { None };
            tracing::info!("load_map: calling renderer.load_map_prefetched for '{}'", map_name);
            renderer.load_map_prefetched(&map_data.gnd, &map_data.rsw, grf, fog, files.take());
            tracing::info!("load_map: renderer.load_map_prefetched done for '{}'", map_name);

            // the map's own effects now; every other effect loads a little each frame (`effect_loader`)
            spr_paths.sort();
            spr_paths.dedup();
            for path in spr_paths {
                self.effect_sprites.load(
                    path,
                    grf,
                    &renderer.device.device,
                    &renderer.device.queue,
                    &renderer.texture_cache.bind_group_layout,
                );
            }

            str_names.sort();
            str_names.dedup();
            for name in &str_names {
                self.str_effects.load(
                    name,
                    self.effect_loader.other_names(name),
                    grf,
                    &mut renderer.texture_cache,
                    &renderer.device.device,
                    &renderer.device.queue,
                );
            }
        }

        if let Some(renderer) = &mut self.renderer
            && let Some(gat) = &self.game.session.gat
        {
            let mut grid = GridSelectorRenderer::new(
                &renderer.device.device,
                &renderer.device.queue,
                renderer.device.scene_format,
                &renderer.global_uniforms,
                &mut renderer.texture_cache,
                grf,
            );
            grid.build_grid_mesh(
                &renderer.device.device,
                gat,
                map_data.gnd.width,
                map_data.gnd.height,
                map_data.gnd.zoom,
            );
            renderer.grid_selector = Some(grid);
        }
        let t_render = t0.elapsed().as_millis();

        if let Some(track) = bgm_track {
            self.play_bgm_track(&track);
        }
        self.place_map_signs(map_name);
        self.show_map_title(map_name);
        tracing::info!(
            "map load: {map_name} {} ms (data {t_data}, renderer+effects+grid {}, bgm+signs+title {})",
            t0.elapsed().as_millis(),
            t_render - t_data,
            t0.elapsed().as_millis() - t_render
        );
    }

    fn position_camera_at(&mut self, cell_x: f32, cell_y: f32) {
        self.aim_camera_at(cell_x, cell_y, false);
    }

    /// Jump the camera onto a cell without the usual glide: on map entry and
    /// warps the old target is meaningless.
    fn warp_camera_to(&mut self, cell_x: f32, cell_y: f32) {
        self.aim_camera_at(cell_x, cell_y, true);
    }

    fn aim_camera_at(&mut self, cell_x: f32, cell_y: f32, snap: bool) {
        if let (Some(coords), Some(renderer)) = (&self.game.session.map_coords, &mut self.renderer)
        {
            input::position_camera_at(
                &mut renderer.camera,
                self.game.session.gat.as_ref(),
                coords,
                cell_x,
                cell_y,
            );
            if snap {
                renderer.camera.snap_target();
            }
        }
    }

    fn hovered_cell(&self) -> Option<(i32, i32)> {
        let (renderer, coords, screen_w, screen_h) = self.screen_dims()?;
        input::hovered_cell(
            self.input.mouse_position,
            &renderer.camera,
            screen_w,
            screen_h,
            coords,
            self.game.session.gat.as_ref(),
        )
    }

    pub(crate) fn is_gm_account(&self) -> bool {
        let account_id = self
            .game
            .session
            .login_session
            .as_ref()
            .map_or(0, |s| s.account_id);
        self.config.is_gm_account(account_id)
    }

    fn spawn_network(&mut self) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        self.channel.cmd_tx = Some(cmd_tx);
        self.channel.event_rx = Some(event_rx);
        self.channel.emblem_jobs = emblem_web::spawn(event_tx.clone());

        let packetver = self.active_packetver;
        let debug_delay_ms = self.config.debug_network_delay_ms;
        let start_time = self.start_time;
        // Spawn on dedicated thread with single-threaded runtime
        // because network_loop uses non-Send packet types
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to create network runtime");
            rt.block_on(network_loop(
                cmd_rx,
                event_tx,
                packetver,
                debug_delay_ms,
                start_time,
            ));
        });
    }

    /// fy3 (rv4 C3): the world is drawn edge to edge (the iOS view fills the screen) and the interface keeps inside the
    /// safe area: its insets (winit's, in points) to the UI in pixels, the UI's screen the safe area's (none on the TV)
    fn sync_safe_area(&mut self) {
        #[cfg(target_os = "ios")]
        let points = winit::platform::ios::safe_insets();
        #[cfg(not(target_os = "ios"))]
        let points = [0.0f64; 4];
        let scale = self.window.as_ref().map_or(1.0, |w| w.scale_factor());
        let px = if crate::tv::active() { [0.0; 4] } else { points.map(|p| (p * scale) as f32) };
        let Some(renderer) = &self.renderer else { return };
        let (w, h) = (renderer.device.surface_config.width as f32, renderer.device.surface_config.height as f32);
        if let Some(ui_ctx) = &mut self.ui_context
            && ui_ctx.safe_px != px
        {
            ui_ctx.safe_px = px;
            ui_ctx.set_surface_px(w, h);
            tracing::info!(
                "safe area: insets {px:?} px; the world on {w}x{h} px, the interface on {:.0}x{:.0} units",
                ui_ctx.screen_width,
                ui_ctx.screen_height
            );
        }
    }

    fn build_ui(&mut self, elapsed: f32) -> (UiOutput, Vec<GameEvent>) {
        nostalre_profiling::profile_function!();
        let now_ms = self.start_time.elapsed().as_millis() as u64;
        self.sync_safe_area();
        if let Some(ui_ctx) = &mut self.ui_context {
            ui_ctx.now_ms = now_ms;
        }
        let account_bg = self.account_background.clone();
        if self.game.session.app_state == AppState::InGame {
            self.refresh_equipment_attributes();
            self.fill_menu_settings();
        }
        if self.game_files_missing {
            return match (&mut self.ui_context, &self.renderer) {
                (Some(ui_ctx), Some(renderer)) => {
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        false,
                        None,
                        &self.saved_window_positions,
                    );
                    let quit = match GAME_FILES_NOTICE.get() {
                        // ai: the host's own words (Linux: the download's name and where it goes)
                        Some((title, paragraphs)) => nostalre_ui_component::account::game_files::build_text(
                            &mut ui,
                            title,
                            paragraphs,
                            exit_hook().is_some(),
                        ),
                        None => nostalre_ui_component::account::game_files::build(
                            &mut ui,
                            &game_files_place(self.config.install_dir.as_deref()),
                            exit_hook().is_some(),
                        ),
                    };
                    if quit && let Some(exit) = exit_hook() {
                        exit();
                    }
                    (ui.finish(), Vec::new())
                }
                _ => (UiOutput::default(), Vec::new()),
            };
        }
        if self.solo_entering && self.game.session.app_state != AppState::InGame {
            return match (&mut self.ui_context, &self.renderer) {
                (Some(ui_ctx), Some(renderer)) => {
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        false,
                        None,
                        &self.saved_window_positions,
                    );
                    let line = match &self.game.session.selected_character {
                        // d29: a dropped connection made again
                        _ if self.reconnecting => "Reconnecting…".to_string(),
                        _ if self.select_retry.is_some() => {
                            "Waiting for the map server…".to_string()
                        }
                        Some(character) => format!("Entering as {}…", character.name),
                        None => "Entering…".to_string(),
                    };
                    nostalre_ui_component::account::draw_entering(
                        &mut ui,
                        account_bg.clone().map(Into::into),
                        &line,
                    );
                    (ui.finish(), Vec::new())
                }
                _ => (UiOutput::default(), Vec::new()),
            };
        }
        // fx3 (L1): the title screen in front of the account screens at launch, the servers starting behind it
        if !self.title_done {
            let state = self.game.session.app_state;
            // only where the client logs in by itself (this device's game): a login window waits for the player
            if state == AppState::InGame
                || self.account_dialog.state.is_some()
                || self.remote.screen.is_some()
                || self.auto_login().is_none()
            {
                self.title_done = true;
            } else if let (Some(ui_ctx), Some(renderer)) = (&mut self.ui_context, &self.renderer) {
                let mut ui = UiFrame::new(
                    ui_ctx,
                    &renderer.font_atlas,
                    &mut self.ui_state_cache,
                    elapsed,
                    false,
                    None,
                    &self.saved_window_positions,
                );
                let ready = matches!(state, AppState::CharacterSelect | AppState::CharacterCreate);
                let label = nostalre_game::build_info::label();
                if nostalre_ui_component::account::title::build(&mut ui, account_bg.clone().map(Into::into), ready, &label) {
                    tracing::info!("title: started");
                    self.title_done = true;
                    self.title_started = Some(ui.elapsed_secs);
                }
                return (ui.finish(), Vec::new());
            }
        }
        match self.game.session.app_state {
            AppState::LoginServerSelect => {
                if let (Some(ui_ctx), Some(renderer), Some(server_win)) = (
                    &mut self.ui_context,
                    &self.renderer,
                    &mut self.login_server_list_window,
                ) {
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        server_win.has_grf_textures,
                        None,
                        &self.saved_window_positions,
                    );
                    nostalre_ui_component::account::draw_background(
                        &mut ui,
                        account_bg.clone().map(Into::into),
                    );
                    if self.account_dialog.state.is_some() {
                        ui.block_keyboard();
                    }
                    let events = server_win.build(&mut ui);
                    self.account_dialog.build(&mut ui);
                    (ui.finish(), events)
                } else {
                    (UiOutput::default(), Vec::new())
                }
            }
            AppState::Login => {
                if let (Some(ui_ctx), Some(renderer)) = (&mut self.ui_context, &self.renderer) {
                    // rs: the Connect screen keeps its own focus (the login window's is forced each frame)
                    let initial_focus = match self.login_window.focus {
                        _ if self.remote.screen.is_some() => None,
                        LoginFocus::Username => Some(USERNAME_ID),
                        LoginFocus::Password => Some(PASSWORD_ID),
                    };
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        self.login_window.has_grf_textures,
                        initial_focus,
                        &self.saved_window_positions,
                    );
                    nostalre_ui_component::account::draw_background(
                        &mut ui,
                        account_bg.clone().map(Into::into),
                    );
                    if self.account_dialog.state.is_some() {
                        ui.block_keyboard();
                    }
                    // rs: Play online's Connect screen in the login state
                    if let Some(remote) = &mut self.remote.screen {
                        let action = remote.build(&mut ui);
                        self.account_dialog.build(&mut ui);
                        let out = ui.finish();
                        if let Some(action) = action {
                            self.remote_action(action);
                        }
                        return (out, Vec::new());
                    }
                    let events = self.login_window.build(&mut ui);
                    self.account_dialog.build(&mut ui);
                    (ui.finish(), events)
                } else {
                    (UiOutput::default(), Vec::new())
                }
            }
            AppState::ServerSelect => {
                if let (Some(ui_ctx), Some(renderer), Some(server_win)) = (
                    &mut self.ui_context,
                    &self.renderer,
                    &mut self.server_list_window,
                ) {
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        server_win.has_grf_textures,
                        None,
                        &self.saved_window_positions,
                    );
                    nostalre_ui_component::account::draw_background(
                        &mut ui,
                        account_bg.clone().map(Into::into),
                    );
                    if self.account_dialog.state.is_some() {
                        ui.block_keyboard();
                    }
                    let events = server_win.build(&mut ui);
                    self.account_dialog.build(&mut ui);
                    (ui.finish(), events)
                } else {
                    (UiOutput::default(), Vec::new())
                }
            }
            AppState::CharacterSelect => {
                if let (Some(ui_ctx), Some(renderer), Some(char_win)) = (
                    &mut self.ui_context,
                    &self.renderer,
                    &mut self.char_select_window,
                ) {
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        char_win.has_grf_textures,
                        None,
                        &self.saved_window_positions,
                    );
                    nostalre_ui_component::account::draw_background(
                        &mut ui,
                        account_bg.clone().map(Into::into),
                    );
                    if self.account_dialog.state.is_some() {
                        ui.block_keyboard();
                    }
                    // iOS: a glass sheet at the HUD's scale, sized for touch itself (char_select_window.rs
                    // `build_glass`): not magnified
                    let events = char_win.build(&mut ui);
                    let online = char_win.take_online();
                    self.account_dialog.build(&mut ui);
                    // fx3 (L1): the title's art fading off
                    if let Some(from) = self.title_started
                        && !nostalre_ui_component::account::title::fade(&mut ui, account_bg.clone().map(Into::into), elapsed - from)
                    {
                        self.title_started = None;
                    }
                    let out = ui.finish();
                    // rs: Play online / Single player
                    if online && events.is_empty() {
                        self.remote_char_select_button();
                        return (out, Vec::new());
                    }
                    (out, events)
                } else {
                    (UiOutput::default(), Vec::new())
                }
            }
            AppState::CharacterCreate => {
                if let (Some(ui_ctx), Some(renderer), Some(create_win)) = (
                    &mut self.ui_context,
                    &self.renderer,
                    &mut self.char_create_window,
                ) {
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        create_win.has_grf_textures,
                        None,
                        &self.saved_window_positions,
                    );
                    nostalre_ui_component::account::draw_background(
                        &mut ui,
                        account_bg.clone().map(Into::into),
                    );
                    if self.account_dialog.state.is_some() {
                        ui.block_keyboard();
                    }
                    // iOS: a glass sheet at the HUD's scale (char_create_window.rs `build_glass`): not magnified
                    let events = create_win.build(&mut ui);
                    self.account_dialog.build(&mut ui);
                    if let Some(from) = self.title_started
                        && !nostalre_ui_component::account::title::fade(&mut ui, account_bg.clone().map(Into::into), elapsed - from)
                    {
                        self.title_started = None;
                    }
                    (ui.finish(), events)
                } else {
                    (UiOutput::default(), Vec::new())
                }
            }
            AppState::InGame => {
                let render_list = self.compute_render_list();
                // d19: where the controller's target is drawn, for its plate next frame
                self.note_soft_target_drawn(&render_list);
                // d29: a window opened from the menu closed: back to the menu
                self.menu_return_frame();
                // ts: a skill used from the menu's Skills screen (sent last frame, the menu closed): with the controller
                // it goes at the soft target as its hotbar press does; by touch it waits for the tap on its target
                // nm: Items was left: the new items it showed are seen
                let seen = self.windows.menu.take_seen_new();
                if !seen.is_empty() {
                    self.new_items_seen(seen);
                }
                if std::mem::take(&mut self.windows.menu.used_skill) {
                    let pad = self.pad_mode_active();
                    if crate::script::trace() {
                        tracing::info!("trace: skill from the menu ({})", if pad { "controller: the soft target" } else { "touch: its targeting" });
                    }
                    if pad {
                        self.pad_resolve_pending(None);
                    }
                }
                // d28: the drops on the ground, ringed by rarity; the quest tracker (a tap on it walks there)
                self.windows.hud.input.loot_glows = self.loot_glows();
                self.sync_item_quests();
                self.windows.hud.input.quest = self.quest_tracker_view();
                let taps = std::mem::take(&mut self.windows.hud.quest_taps);
                self.quest_tracker_taps(taps);
                // sx: the memorial dungeon's strip and warnings
                self.instance_frame();
                // mH-4: a potion button tapped last frame
                if let Some(pool) = self.windows.hud.potion_tap.take() {
                    self.use_best_potion(pool, "touch");
                }
                // au: a potion button held: auto-potion for its pool on or off
                if let Some(pool) = self.windows.hud.potion_long.take() {
                    self.toggle_auto_potion_pool(pool);
                }
                // mH-2: a pickup line tapped: the item's sheet (equipment compared with what is worn)
                if let Some(index) = self.windows.hud.feed_tap.take() {
                    tracing::info!("loot feed: sheet of bag item {index}");
                    self.pending_events.push(GameEvent::ShowItemInfo { index });
                }
                // pj: a pickup line's actions opened or closed (the log the sims look for)
                if let Some(open) = self.windows.hud.loot_feed.open_changed() {
                    match open {
                        Some(name) => tracing::info!("loot feed: actions of {name}"),
                        None => tracing::info!("loot feed: actions closed"),
                    }
                }
                // sg/pj: a pickup line's Junk action tapped: the item marked junk (through the d28b guard)
                if let Some(item_id) = self.windows.hud.loot_feed.take_junk_tap() {
                    tracing::info!("loot feed: item {item_id} marked junk (touch)");
                    self.pending_events.push(GameEvent::JunkToggled { item_id });
                }
                // sg: the junk rules' picks, from the bag as it is
                self.refresh_auto_junk();
                // mD: the "take me there" strip (a tap on it stops the walk)
                if std::mem::take(&mut self.windows.hud.travel_stop) {
                    if self.travel.active.is_some() {
                        self.stop_travel(Some("Walk stopped"));
                    } else if self.game.navigation.take().is_some() {
                        // fx3 (rv3 F2): the guide's strip tapped: the guide put away
                        tracing::info!("navigation: guide put away (its strip tapped)");
                    }
                }
                // d56a: the world map's "Route here" walks there ("take me there"; any movement input stops it)
                self.world_map_route();
                // fx3 (rv3 Q5): by touch the quest card is a quest walk's display (its step, arrow and distance; a tap
                // on it stops the walk): the strip only for walks asked from the map
                self.windows.hud.input.travel = self.travel_banner().filter(|_| !self.quest_card_routes()).or_else(|| self.guide_banner());
                // d56b: a boss's warned cast, the HUD's banner over everything
                self.windows.hud.input.boss = self.boss_banner();
                // the quest list's Track / Untrack button shows which quest is tracked
                self.windows.quest_window.tracked = (!self.quest_track.hidden).then(|| self.tracked_quest_id()).flatten();
                // fx3: the picked quest's curated step in Quests too (the card's words)
                self.windows.quest_window.step_now = self.windows.quest_window.selected().and_then(|id| self.curated_step(id).map(|s| (id, s)));
                // fx3 (rv3 Q3): Go greyed with its reason where the picked quest's step has no way from here
                self.windows.quest_window.go_block = match self.windows.quest_window.selected().filter(|_| self.windows.quest_window.is_open()) {
                    Some(id) => self.quest_go_block(id).map(|why| (id, why)),
                    None => None,
                };
                // fx1 (rv1 B8): the touch Target button's pick, the frame's target by touch
                let touch_pick = self.touch_pick();
                if let (Some(ui_ctx), Some(renderer)) = (&mut self.ui_context, &self.renderer) {
                    let mut ui = UiFrame::new(
                        ui_ctx,
                        &renderer.font_atlas,
                        &mut self.ui_state_cache,
                        elapsed,
                        self.windows.system_menu.has_grf_textures,
                        None,
                        &self.saved_window_positions,
                    );
                    // d28b: a question over the shop takes the shop's keys
                    self.windows.npc_shop.question_up = self.windows.confirm_dialog.state.is_some();
                    // d27b: the top target frame: the controller's soft-locked monster first, the banner's turn, R3's ask
                    // fx1 (rv1 B8): by touch the Target button's pick
                    self.windows.hud.focus_target = if ui.ctx.pad_labels || self.windows.hud.portrait { self.gamepad.console.soft_monster_id() } else { touch_pick };
                    self.windows.hud.input.banner = self.transition.banner_up();
                    self.windows.hud.input.toggle_breakdown |= std::mem::take(&mut self.gamepad.console.toggle_breakdown);
                    // d29: photo mode: no HUD, no windows; only its own controls (none on the photo's frame)
                    let events = if let Some(p) = &mut self.photo {
                        self.windows.hud.hidden();
                        self.photo_ui = photo::build_photo_ui(&mut ui, p);
                        Vec::new()
                    } else {
                        crate::ui::build_in_game_ui(
                            &mut self.game,
                            &mut self.windows,
                            &mut ui,
                            &|name| renderer.texture_cache.texture_size(name),
                            &render_list,
                        )
                    };
                    // d27: the map change's fade and the area's name, over everything (fx1: in the HUD's free middle)
                    self.transition.place = self.windows.hud.banner_place(&ui);
                    self.transition.draw(&mut ui);
                    // d36: the move lab's tag (NOSTALRE_MOVE_PROTO=1): which mode, at the top in the middle
                    if crate::input::gamepad::move_lab::enabled() {
                        let label = format!(
                            "MOVE LAB · {}",
                            crate::input::gamepad::move_lab::MODE_LABELS[self.config.move_lab_mode.min(3) as usize]
                        );
                        let g = nostalre_ui_component::glass::measure_bold(&ui, &label, 0.85) + 24.0;
                        let x = ((ui.ctx.screen_width - g) / 2.0).floor();
                        let r = nostalre_ui::rect::Rect::new(x, 2.0, g, 24.0);
                        nostalre_ui_component::glass::push(&mut ui, nostalre_ui_component::glass::rounded(r, 12.0, [0.55, 0.08, 0.12, 0.85]));
                        let b = nostalre_ui_component::glass::baseline_in(&ui, r, 0.85);
                        nostalre_ui_component::glass::text_bold(&mut ui, x + 12.0, b, &label, [1.0, 1.0, 1.0, 1.0], 0.85);
                    }
                    // d26: the comparisons the screens drew: ask the map server for the next, take its answer
                    let _ = nostalre_game::item_db::ItemDb::get(); // read once, on a thread, from the first frame
                    let _ = nostalre_game::combat_feel::is_boss_mob(0); // mG: the bosses, read the same way
                    let _ = nostalre_game::skill_db::SkillDb::get();
                    let fingerprint = nostalre_game::compare::fingerprint(&self.game.character);
                    self.game.character.compare.tick(compare_hook(), fingerprint);
                    // d27: the target's matchup and the stat previews the screens drew
                    let hooks = QUERY_HOOKS.get().copied();
                    let worn = fingerprint ^ self.game.character.active_statuses.len() as u64;
                    // the monsters the plates show: the soft-locked one, the one attacked (or last attacked)
                    let soft = self.gamepad.console.soft_monster_id();
                    let monsters: Vec<u32> = [soft, self.game.combat.attack_target_id, self.game.combat.last_attacked_enemy]
                        .into_iter()
                        .flatten()
                        .filter(|id| {
                            self.game.world.entities.get(*id).is_some_and(|e| e.category() == nostalre_game::entity::EntityCategory::Monster)
                        })
                        .collect();
                    for id in monsters {
                        self.game.character.matchup.want(id, worn);
                    }
                    self.game.character.matchup.tick(hooks.map(|h| h.matchup), worn, "matchup");
                    self.game.character.stat_preview.tick(hooks.map(|h| h.stat), fingerprint, "stat preview");
                    // the character's own totals each time they change (to check an answer against a real equip)
                    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    if LAST.swap(fingerprint, std::sync::atomic::Ordering::Relaxed) != fingerprint && crate::script::trace() {
                        let t = nostalre_game::compare::StatusTotals::of(&self.game.character);
                        tracing::info!("compare: character totals now {:?}", t.rows());
                    }

                    let mut overlay_lines: Vec<String> = Vec::new();
                    // hf: the frame-rate overlay (Settings › Graphics, or /show_fps): top middle, under the island
                    if self.config.fps_overlay || self.game.show_fps {
                        let screen = (renderer.device.surface_config.width, renderer.device.surface_config.height);
                        let lines = match &self.frame_stats.last {
                            Some(sum) => sum.lines(paced_fps(&self.cadence), screen, renderer.last_world_size).to_vec(),
                            None => vec![format!("{:.0} fps (measuring)", self.fps_smoothed)],
                        };
                        let scale = 0.8;
                        let w = lines.iter().map(|l| nostalre_ui_component::glass::measure_bold(&ui, l, scale)).fold(0.0, f32::max) + 20.0;
                        let lh = 18.0;
                        let x = ((ui.ctx.screen_width - w) / 2.0).floor();
                        let r = nostalre_ui::rect::Rect::new(x, 8.0, w, 8.0 + lh * lines.len() as f32);
                        nostalre_ui_component::glass::push(&mut ui, nostalre_ui_component::glass::rounded(r, 8.0, [0.0, 0.0, 0.0, 0.62]));
                        for (i, line) in lines.iter().enumerate() {
                            let row = nostalre_ui::rect::Rect::new(x, r.y + 4.0 + i as f32 * lh, w, lh);
                            let b = nostalre_ui_component::glass::baseline_in(&ui, row, scale);
                            let colour = if i == 0 { [1.0, 0.9, 0.3, 1.0] } else { [0.92, 0.94, 1.0, 1.0] };
                            nostalre_ui_component::glass::text_bold(&mut ui, x + 10.0, b, line, colour, scale);
                        }
                    }
                    if self.game.show_ping {
                        let local_ms = self.start_time.elapsed().as_millis() as u32;
                        let st = &self.game.session.server_time;
                        let est = st.estimated_server_tick(local_ms);
                        let offset = est as i64 - local_ms as i64;
                        overlay_lines.push(format!(
                            "net sync: {}",
                            if st.is_synced() { "yes" } else { "no" }
                        ));
                        overlay_lines.push(format!(
                            "rtt: {} ms (avg {:.0})",
                            st.rtt(),
                            st.rtt_avg()
                        ));
                        overlay_lines.push(format!("server tick est: {est}"));
                        overlay_lines.push(format!("offset: {offset} ms"));
                    }
                    if !overlay_lines.is_empty() {
                        const MINIMAP_LEFT_MARGIN: f32 = 130.0;
                        const PADDING: f32 = 10.0;
                        let color = [1.0, 0.9, 0.25, 1.0];
                        let shadow = [0.0, 0.0, 0.0, 0.9];
                        let right_x =
                            (ui.ctx.screen_width - MINIMAP_LEFT_MARGIN - PADDING).max(0.0);
                        for (i, line) in overlay_lines.iter().enumerate() {
                            let y = 10.0 + i as f32 * 16.0;
                            let tw = ui.atlas.measure_text(line);
                            let x = right_x - tw;
                            ui.text(x + 1.0, y + 1.0, line, shadow);
                            ui.text(x, y, line, color);
                        }
                    }

                    (ui.finish(), events)
                } else {
                    (UiOutput::default(), Vec::new())
                }
            }
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(window) = &self.window {
            // back on screen (Android): the native window is new, draw on a surface of it
            if self.suspended {
                self.suspended = false;
                if let Some(renderer) = &mut self.renderer {
                    renderer.recreate_surface(window.clone());
                }
                window.request_redraw();
            }
            return;
        }

        let attrs = WindowAttributes::default()
            .with_title(if nostalre_resources::platform::handheld() { "PlayRO" } else { "nostalRE" })
            .with_inner_size(winit::dpi::LogicalSize::new(
                self.config.screen_width,
                self.config.screen_height,
            ));
        // pI: landscape until the game is entered (the portrait layout is the game's only: split.rs)
        #[cfg(target_os = "ios")]
        let attrs = {
            use winit::platform::ios::{ValidOrientations, WindowAttributesExtIOS};
            attrs.with_valid_orientations(ValidOrientations::Landscape)
        };

        let window = Arc::new(event_loop.create_window(attrs).unwrap());
        if self.config.fullscreen {
            window.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        let os_scale = window.scale_factor() as f32;
        let dpi_scale = if self.config.dpi_scale > 0.0 {
            self.config.dpi_scale / 100.0
        } else {
            os_scale
        };
        let mut renderer = block_on(Renderer::new(
            window.clone(),
            self.config.font_px_height(),
            dpi_scale,
        ));
        renderer.set_fog_scale(self.config.custom.fog_scale);
        // mJ: Settings › Comfort's screen filter and palette from the start
        renderer.screen_distortion.set_filter(self.config.comfort.filter_mode());
        nostalre_ui_component::palette::set(self.config.comfort.palette);
        nostalre_game::comfort::set_show_coordinates(self.config.comfort.coordinates);
        renderer.set_world_filtering(self.config.custom.filtering.world, None);
        renderer.set_effect_filtering(self.config.custom.filtering.effects, None);
        self.str_effects
            .set_filtering(self.config.custom.filtering.effects);
        self.effect_sprites
            .set_filtering(self.config.custom.filtering.effects);
        nostalre_renderer::sprite::set_filtering(self.config.custom.filtering.sprites);
        renderer.set_sprite_upscale(
            self.config.custom.filtering.sprite_upscale && self.config.custom.filtering.sprites,
        );
        // mK: Settings › Graphics › Looks
        renderer.set_looks(looks::renderer_looks(self.config.looks));
        // hf: Settings › Graphics › Render resolution
        let (scale, cap) = render_scale_setting(self.config.render_scale);
        renderer.set_world_scale(scale, cap);

        let physical_size = window.inner_size();
        self.window = Some(window);
        self.renderer = Some(renderer);
        let mut ui_ctx = UiContext::new(
            physical_size.width as f32 / dpi_scale,
            physical_size.height as f32 / dpi_scale,
        );
        ui_ctx.dpi_scale = dpi_scale;
        if nostalre_resources::platform::handheld() && !script::flag("NOSTALRE_NO_TOUCH_SIZING") {
            // UIKit points per UI unit: the touch minimum of 44 points (UiFrame::touch_min)
            ui_ctx.points_per_unit = dpi_scale / nostalre_resources::platform::pixels_per_point(os_scale);
            // d28: a finger's drag starts after the same 10 points as on the phone
            self.touch_mouse.set_points_scale(nostalre_resources::platform::pixels_per_point(os_scale) as f64);
        }
        ui_ctx.trace_targets = script::trace();
        ui_ctx.lock_account_windows = true;
        self.ui_context = Some(ui_ctx);

        if !self.config.grf_paths.is_empty() {
            let data_dir = self.config.data_dir.as_deref().map(Path::new);
            match GrfArchive::open_layered(&self.config.grf_paths, data_dir) {
                Ok(mut grf) => {
                    for (path, bytes) in nostalre_game::effect::own_textures::files() {
                        grf.set_override(&path, bytes.to_vec());
                    }
                    // iOS: the HUD's art, from the bundle's hud/ (ios/scripts/package.sh)
                    if self.windows.hud.mobile {
                        // and: an Android host has no bundle beside its executable: NOSTALRE_HUD_DIR names the folder
                        let dir = std::env::var_os("NOSTALRE_HUD_DIR")
                            .map(std::path::PathBuf::from)
                            .or_else(|| std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("hud"))));
                        let mut found = 0;
                        for (name, path) in nostalre_ui_component::hud::MOBILE_ART_FILES
                            .iter()
                            .zip(nostalre_ui_component::hud::MOBILE_ART_PATHS)
                        {
                            if let Some(bytes) = dir.as_ref().and_then(|d| std::fs::read(d.join(format!("{name}.png"))).ok()) {
                                grf.set_override(path, bytes);
                                found += 1;
                            }
                        }
                        tracing::info!("iOS HUD art: {found} of {} files in the bundle's hud/", nostalre_ui_component::hud::MOBILE_ART_FILES.len());
                        // art (rv4 C2): the interface's own painted icons and the doll's slot outlines, beside the HUD's
                        let mut painted = 0;
                        for (name, path) in nostalre_ui_component::painted::FILES.iter().zip(nostalre_ui_component::painted::PATHS) {
                            if let Some(bytes) = dir.as_ref().and_then(|d| std::fs::read(d.join(format!("{name}.png"))).ok()) {
                                grf.set_override(path, bytes);
                                painted += 1;
                            }
                        }
                        tracing::info!("painted icons: {painted} of {} files in the bundle's hud/", nostalre_ui_component::painted::FILES.len());
                        // d39: the HP / SP globes' layers
                        let mut globes = 0;
                        for (name, path) in nostalre_ui_component::hud::pad_bar::GLOBE_FILES
                            .iter()
                            .zip(nostalre_ui_component::hud::pad_bar::GLOBE_PATHS)
                        {
                            if let Some(bytes) = dir.as_ref().and_then(|d| std::fs::read(d.join(format!("{name}.png"))).ok()) {
                                grf.set_override(path, bytes);
                                globes += 1;
                            }
                        }
                        tracing::info!("globe art: {globes} of {} layers in the bundle's hud/", nostalre_ui_component::hud::pad_bar::GLOBE_FILES.len());
                    }
                    // The install's English Equipment Attributes tabs, which kRO's client reads before its archive
                    for (path, bytes) in nostalre_game::data_table::install_ui_textures(
                        self.config.install_dir.as_deref().map(Path::new),
                        "EquipmentPropertiesWnd",
                    ) {
                        grf.set_override(&path, bytes);
                    }
                    println!(
                        "GRF loaded: {} ({} files, {} overlay archive(s), data_dir: {})",
                        self.config.grf_paths[0],
                        grf.file_count(),
                        self.config.grf_paths.len() - 1,
                        self.config.data_dir.as_deref().unwrap_or("none"),
                    );

                    if let Some(renderer) = &mut self.renderer {
                        renderer.try_load_grf_font(&grf);
                        events::preload_window(&mut self.login_window, renderer, &grf);
                        events::preload_window(&mut self.account_dialog, renderer, &grf);
                        // pA4: only the pictures the game data has (most have rag_title2/3 but not rag_title:
                        // a warning at every login), the configured list when none is found
                        let mut present: Vec<String> = self
                            .config
                            .account_backgrounds
                            .iter()
                            .filter(|p| grf.file_exists(p))
                            .cloned()
                            .collect();
                        // pA4: none of them (the iRO data has no rag_title*.bmp): the loading screens' art instead
                        if present.is_empty() {
                            present = (0..10)
                                .map(|i| format!("data/texture/유저인터페이스/loading{i:02}.jpg"))
                                .filter(|p| grf.file_exists(p))
                                .collect();
                            if !present.is_empty() {
                                tracing::info!("login: no rag_title picture in the data: {} loading picture(s) instead", present.len());
                            }
                        }
                        let choices = if present.is_empty() { &self.config.account_backgrounds } else { &present };
                        self.account_background = pick_account_background(choices)
                        .and_then(|path| {
                            renderer
                                .preload_textures(&[path.as_str()], &grf)
                                .then_some(path)
                        });
                    }
                    self.login_window.keep_id = self.config.keep_login_id;
                    if self.config.keep_login_id {
                        self.login_window.username.text = self.config.saved_username.clone();
                        self.login_window.focus = LoginFocus::Password;
                    }

                    self.load_cursor_sprite(&grf);
                    self.load_emotion_sprite(&grf);
                    self.load_status_overlay_sprites(&grf);
                    self.game.data_table.damage_skins =
                        nostalre_game::data_table::load_damage_skins(
                            &grf,
                            self.config.install_dir.as_deref().map(Path::new),
                        );
                    if self.config.damage_skin as usize >= self.game.data_table.damage_skins.len() {
                        // kRO's client takes skin 0 for one the list no longer has (0xd620d0)
                        self.config.damage_skin = 0;
                    }
                    let direction = nostalre_game::damage_number::DamageDirection::from_saved(
                        self.config.damage_dir,
                    );
                    self.game.combat.damage_numbers.direction = direction;
                    self.windows
                        .equipment_window
                        .set_damage_indicator(self.config.damage_skin, direction);
                    if let Some(renderer) = &mut self.renderer {
                        let skin_icons: Vec<&str> = self
                            .game
                            .data_table
                            .damage_skins
                            .iter()
                            .map(|skin| skin.icon.as_str())
                            .collect();
                        renderer.preload_textures(&skin_icons, &grf);
                    }
                    self.load_damage_sprites(&grf);
                    self.game.data_table.accessory = Some(AccessoryTable::load_from_grf(&grf));
                    let item_info = nostalre_game::data_table::load_item_info(&grf);
                    self.game.data_table.styling_shop =
                        nostalre_game::data_table::load_styling_shop(&grf);
                    self.game.data_table.sign_boards =
                        nostalre_game::data_table::load_sign_boards(&grf);
                    nostalre_game::data_table::load_install_tables(
                        &mut self.game.data_table,
                        self.config.install_dir.as_deref().map(Path::new),
                    );
                    nostalre_game::sprite_path::load_hand_looks(&grf, &item_info);
                    self.game.data_table.name = Some(NameTable::load_from_grf(&grf));
                    let mut item_name = ItemNameTable::load(&grf);
                    item_name.fill_from_item_info(&item_info);
                    self.game.data_table.item_name = Some(item_name);
                    let mut item_resource = ItemResourceTable::load(&grf);
                    item_resource.fill_from_item_info(&item_info);
                    let accessory = self.game.data_table.accessory.as_ref();
                    let headgear_view = nostalre_game::data_table::read_view_table(
                        &grf,
                        nostalre_resources::table::HEADGEAR_VIEW,
                    );
                    item_resource.fill_headgear_icons(
                        &headgear_view,
                        |view| accessory?.get_suffix(view).map(str::to_string),
                        |resource| grf.file_exists(&nostalre_resources::ui::item::icon(resource)),
                    );
                    item_resource.fill_card_icons(
                        &grf.read_file(nostalre_resources::table::RATHENA_CARDS)
                            .map(|data| nostalre_formats::lua_table::parse_id_set_table(&data))
                            .unwrap_or_default(),
                    );
                    self.game.data_table.item_resource = Some(item_resource);
                    self.game.data_table.headgear_view = headgear_view;
                    self.game.data_table.item_slot_count = Some(ItemSlotCountTable::load(&grf));
                    self.game.data_table.card_name = Some(CardNameTable::load(&grf));
                    self.game.data_table.card_illustration =
                        Some(CardIllustrationTable::load(&grf));
                    self.game.data_table.item_description = Some(ItemDescriptionTable::load(&grf));
                    self.game.data_table.skill_name = Some(SkillNameTable::load(&grf));
                    self.game.data_table.skill_description =
                        Some(SkillDescriptionTable::load(&grf));
                    let mut skill_use_level = SkillUseLevelTable::load(&grf);
                    if self.config.custom.skill.al_teleport.separate_lvl {
                        skill_use_level.force_level_select(SkillEnum::AlTeleport);
                    }
                    self.game.data_table.skill_use_level = Some(skill_use_level);
                    self.game.data_table.quest_display = Some(
                        nostalre_game::data_table::quest_display_table::QuestDisplayTable::load(
                            &grf,
                        ),
                    );
                    self.game.data_table.msg_string = Some(
                        nostalre_game::data_table::msg_string_table::MsgStringTable::load(&grf),
                    );
                    self.game.data_table.map_position = Some(
                        nostalre_game::data_table::map_position_table::MapPositionTable::load(&grf),
                    );
                    self.game.data_table.map_name =
                        Some(nostalre_game::data_table::map_name_table::MapNameTable::load(&grf));
                    if let Ok(bytes) = grf.read_file(nostalre_resources::table::PET_TALK) {
                        self.game.data_table.pet_talk =
                            Some(nostalre_formats::pettalk::PetTalkTable::parse(&bytes));
                    }
                    // PlayRO: plus data/playro/mp3nametable.txt (the Classic Payon maps' music)
                    if let Some(bytes) = nostalre_game::data_table::read_table_with_extras(
                        &grf,
                        nostalre_resources::table::MP3_NAME,
                    ) {
                        let text = String::from_utf8_lossy(&bytes);
                        self.bgm_table =
                            nostalre_game::sound::bgm_table::parse_mp3_name_table(&text);
                    }
                    let grf = std::sync::Arc::new(grf);
                    self.gr2_loader = Some(sprite::gr2_loader::Gr2Loader::spawn(grf.clone()));
                    self.grf = Some(grf);
                }
                Err(e) => {
                    tracing::error!("Failed to open GRF {}: {e}", self.config.grf_paths[0]);
                    self.game_files_missing = true;
                }
            }
        } else {
            self.game_files_missing = true;
        }

        self.setup_initial_screen();
        self.spawn_network();
        self.play_bgm_track("01.mp3");
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        // and: PlayRO's Android host in controller mode: Back is the controller's B (a pad's B often arrives as Back);
        // in touch play it is Escape (below)
        if input::android_pad::active()
            && self.ui_context.as_ref().is_some_and(|c| c.pad_labels)
            && let WindowEvent::KeyboardInput { event: key, .. } = &event
            && key.logical_key == winit::keyboard::Key::Named(winit::keyboard::NamedKey::BrowserBack)
        {
            if !key.repeat {
                input::android_pad::key(97, key.state == winit::event::ElementState::Pressed);
            }
            return;
        }
        let event = input::touch::back_as_escape(event);
        // mac/host, windows/host, linux/host: the host's look at each real event first (its mouse press is a finger: the touch HUD
        // by mouse)
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if self.synthetic_input == 0
            && let Some(events) = EVENT_FILTER.get().and_then(|filter| filter(&event))
        {
            for event in events {
                self.window_event(event_loop, id, event);
            }
            return;
        }
        if nostalre_resources::platform::handheld() {
            self.ios_keyboard_event(&event);
            // pj: a finger down off the pickup feed (on the world too, which the UI never sees as a click) closes
            // a line's open Junk / Details; the tap then does what it does
            if let WindowEvent::MouseInput { state: winit::event::ElementState::Pressed, button: winit::event::MouseButton::Left, .. } = &event
                && let Some(ctx) = &self.ui_context
                && self.windows.hud.loot_feed.pressed_at(ctx.mouse_x, ctx.mouse_y)
            {
                tracing::info!("loot feed: a tap off the feed at {:.0}, {:.0}", ctx.mouse_x, ctx.mouse_y);
            }
        }
        if let WindowEvent::KeyboardInput { event: key, .. } = &event
            && self.gamepad.key(key)
        {
            return;
        }
        // fx3 (rv3 T9): a key typed with the on-screen keyboard down is a hardware keyboard's: Settings then shows
        // its Keys and Chat lines pages
        if nostalre_resources::platform::handheld()
            && self.synthetic_input == 0
            && !self.ios_keyboard.shown
            && let WindowEvent::KeyboardInput { event: key, .. } = &event
            && key.state == winit::event::ElementState::Pressed
            // Android's Back arrives as Escape (back_as_escape): not a keyboard
            && !matches!(
                key.logical_key,
                winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape | winit::keyboard::NamedKey::BrowserBack | winit::keyboard::NamedKey::GoBack)
            )
        {
            nostalre_ui_component::menu::set_keyboard_seen();
        }
        // d28: a real mouse or trackpad (not a finger's or a controller's synthetic one, not iOS): the cursor is drawn
        // on a handheld host (the Deck's trackpad) until a finger lands again
        // d40: a move counts only when the pointer really moved from where it was: gamescope (the Deck's Game Mode)
        // sends one at launch with the pointer in the middle, which drew the cursor there for good
        let moved = match &event {
            WindowEvent::CursorMoved { position, .. } if self.synthetic_input == 0 => {
                let last = self.last_pointer.replace((position.x, position.y));
                last.is_some_and(|(x, y)| (position.x - x).abs() + (position.y - y).abs() > 2.0)
            }
            WindowEvent::MouseInput { .. } => true,
            _ => false,
        };
        if self.synthetic_input == 0
            && moved
            && let WindowEvent::CursorMoved { device_id, .. } | WindowEvent::MouseInput { device_id, .. } = &event
            // macOS: winit gives every device the dummy id; the Mac's mouse is real
            && (*device_id != winit::event::DeviceId::dummy() || cfg!(target_os = "macos"))
            && !cfg!(target_os = "ios")
            && !self.real_mouse
        {
            self.real_mouse = true;
            tracing::info!("input: a real mouse: the cursor is drawn");
        }
        // kbm: a desktop host's mouse moved or clicked (not the game's own synthetic events): mouse & keyboard
        // (Automatic); Windows may follow a touchscreen's finger with a mouse move of its own: not within a moment of
        // one
        if self.synthetic_input == 0
            && moved
            && nostalre_resources::platform::desktop_input()
            && self.ui_context.is_some()
            && self.gamepad.console.finger_at.is_none_or(|t| t.elapsed() > std::time::Duration::from_millis(800))
        {
            self.input_seen(nostalre_game::display::InputSource::Mouse);
            if self.ui_context.as_ref().is_some_and(|c| c.kbm) && !self.real_mouse {
                self.real_mouse = true;
                tracing::info!("input: mouse & keyboard: the cursor is drawn");
            }
        }
        if let WindowEvent::Touch(touch) = event {
            // mac/host: its touches are the mouse's left button, so the cursor stays drawn; windows/host: the same for
            // its mouse touches (the dummy device id), while a touchscreen's real finger hides it
            // kbm: the filter's touches carry MOUSE_TOUCH_ID (winit gives Windows' mouse and touchscreen the same
            // device id, so the old dummy-id test took every finger for the mouse)
            let mouse_touch = cfg!(target_os = "macos")
                || (cfg!(any(target_os = "windows", target_os = "linux"))
                    && touch.id & nostalre_resources::platform::MOUSE_TOUCH_ID != 0);
            if !mouse_touch && std::mem::take(&mut self.real_mouse) {
                tracing::info!("input: a finger: the cursor is hidden");
            }
            if !mouse_touch {
                self.gamepad.console.finger_at = Some(Instant::now());
            }
            let mut on_control = false;
            // d60v: Settings › Controls › Controller holds controller mode (a controller connected)
            let locked = self.controller_locked();
            // a finger after a controller: the on-screen controls and the hints come back; d29: not a tap that
            // only answers the death screen (its Restart), nor while photo mode is up
            // kbm: on a desktop host only a touchscreen's real finger brings the touch controls; the mouse's touches
            // (its left button while the mouse is a finger) are the mouse: mouse & keyboard
            if self.ui_context.is_some() {
                let pad_labels = self.ui_context.as_ref().is_some_and(|c| c.pad_labels);
                if locked {
                    if pad_labels && touch.phase == winit::event::TouchPhase::Started {
                        tracing::info!("input: a finger: controller mode kept (Controls: Controller)");
                    }
                } else if !self.game.session.player_dead && self.photo.is_none() {
                    let source = if mouse_touch && nostalre_resources::platform::desktop_input() {
                        nostalre_game::display::InputSource::Mouse
                    } else {
                        nostalre_game::display::InputSource::Finger
                    };
                    self.input_seen(source);
                } else if pad_labels {
                    tracing::info!("input: a finger on the death screen: controller mode kept");
                }
            }
            if let Some(ctx) = &mut self.ui_context {
                let (x, y) = ctx.handle_touch(&touch);
                // a window drawn over a control takes the finger
                on_control = self.game.session.app_state == AppState::InGame
                    && self
                        .windows
                        .hud
                        .touch_zones()
                        .iter()
                        .any(|r| r.contains(x, y))
                    && !self.ui_state_cache.window_drawn_at(x, y);
            }
            self.synthetic_input += 1;
            for mouse in self.touch_mouse.translate(touch, on_control) {
                self.window_event(event_loop, id, mouse);
            }
            self.synthetic_input -= 1;
            return;
        }
        // d22: the phone's window resized while the TV draws: kept for the way back (the UI and the surface are the
        // TV's)
        if let WindowEvent::Resized(size) = &event
            && self.tv_absorbs_resize(size.width, size.height)
        {
            return;
        }
        if let Some(ui_ctx) = &mut self.ui_context {
            ui_ctx.handle_event(&event);
        }

        match event {
            WindowEvent::CloseRequested => self.handle_close_requested(event_loop),
            WindowEvent::Resized(size) => self.handle_resize(size),
            WindowEvent::Focused(focused) => self.handle_focus_changed(focused),
            WindowEvent::MouseInput { state, button, .. } => self.handle_mouse_input(state, button),
            WindowEvent::CursorMoved { position, .. } => self.handle_cursor_moved(position),
            WindowEvent::KeyboardInput { event, .. } => self.handle_keyboard_input(event),
            WindowEvent::ModifiersChanged(modifiers) => self.handle_modifiers_changed(modifiers),
            WindowEvent::RedrawRequested if self.suspended => {}
            // fe: on iOS no frame before the scene has its size and its turn: the first, at winit's 1024x768-point
            // default, and those of a phone held upright at launch (the account screens are landscape's: iOS turns
            // them about 0.8 s later) showed the title art in part of the screen. The dark launch screen stays
            WindowEvent::RedrawRequested if cfg!(target_os = "ios") && self.launch_layout_pending() => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                let frame_start = Instant::now();
                // d37d: where a slow frame's time goes (the lab logs frames over 20 ms: "lab slow frame")
                let mut marks: Vec<(&'static str, Instant)> = Vec::with_capacity(12);
                self.send_script_events(event_loop);
                self.synthetic_input += 1;
                for mouse in self
                    .touch_mouse
                    .frame_with(self.input.ui_hovered, Instant::now())
                {
                    self.window_event(event_loop, id, mouse);
                }
                self.synthetic_input -= 1;
                // d22: onto the TV or back to the phone before this frame is drawn
                self.tv_frame();
                // pI: the DS-style portrait layout (before the world is projected this frame)
                self.portrait_frame();
                self.gamepad_frame(event_loop, id);
                self.fame_frame();
                if nostalre_resources::platform::handheld() {
                    self.ios_long_press_frame();
                }
                self.profiler.new_frame();
                nostalre_profiling::profile_scope!("frame");
                let elapsed = self.start_time.elapsed().as_secs_f32();

                marks.push(("input", Instant::now()));
                self.handle_game_events(event_loop);
                marks.push(("net events", Instant::now()));
                // tf: after this frame's packets, not before: a stance's answer that came during a long frame (tk-a:
                // 0.47-0.7 s under a loaded simulator) is seen before its 0.25 s retry, which otherwise went out
                // too and switched the stance straight back off (status 135 on, then off: no kick windows at all)
                self.combo_press_frame();
                self.apply_script_input();
                // iOS: a prompt drawn this frame rises above the on-screen keyboard while it is up
                if let Some(ctx) = &mut self.ui_context {
                    // d57b: and under the finger whose tap put it away, until it lifts (the tap lands where it was aimed)
                    ctx.keyboard_up = nostalre_resources::platform::handheld() && self.ios_keyboard.raised();
                    // cb: the keyboard's top as iOS reports it (the touch chat's compose bar sits on it)
                    #[cfg(target_os = "ios")]
                    {
                        let scale = self.window.as_ref().map_or(1.0, |w| w.scale_factor()) as f32;
                        let (_, oy) = ctx.origin();
                        let d = ctx.dpi_scale.max(0.01);
                        ctx.keyboard_top = winit::platform::ios::keyboard_top()
                            .filter(|_| self.text_entry.system_up)
                            .map(|top| top as f32 * scale / d - oy);
                    }
                }

                // kg: Reduce motion (marquee: long names cut instead of sliding)
                if let Some(ctx) = &mut self.ui_context {
                    ctx.reduce_motion = self.config.comfort.reduce_motion;
                }
                let (
                    UiOutput {
                        draw_calls: ui_draw_calls,
                        tooltip_draw_calls,
                        any_hovered: ui_any_hovered,
                        any_interactive_hovered: ui_any_interactive,
                    },
                    ui_events,
                ) = self.build_ui(elapsed);
                self.input.ui_hovered = ui_any_hovered;
                // d20: the targets this frame drew, for the controller's focus next frame
                nostalre_ui::frame::finish_pad_targets(&mut self.ui_state_cache);
                if nostalre_resources::platform::handheld() {
                    self.sync_keyboard();
                    self.report_ios_art();
                }
                // kb: the controller's on-screen keyboard over everything (or the chip by a field that waits for it)
                let mut tooltip_draw_calls = tooltip_draw_calls;
                if nostalre_resources::platform::handheld() {
                    tooltip_draw_calls.extend(self.text_entry_overlay(elapsed));
                }
                if script::trace() {
                    nostalre_ui::frame::finish_targets(&mut self.ui_state_cache);
                    if let Some(distance) = self.renderer.as_ref().map(|r| r.camera.distance)
                        && (distance - self.trace_zoom).abs() > 0.5
                    {
                        tracing::info!("trace: camera zoom distance {distance:.1}");
                        self.trace_zoom = distance;
                    }
                }
                let menu_art = self.windows.menu.take_wanted_textures();
                if !menu_art.is_empty() {
                    self.preload_item_icons(menu_art);
                }
                // d26: the comparison cards' icons (worn items, the compared one)
                let compare_art = nostalre_ui_component::compare::take_wanted_textures();
                if !compare_art.is_empty() {
                    self.preload_item_icons(compare_art);
                }
                // mH-4: the potion buttons' icons
                let potion_art = nostalre_ui_component::hud::potion::take_wanted_textures();
                if !potion_art.is_empty() {
                    self.preload_item_icons(potion_art);
                }
                // pS: the glass shop's details pane (the item's collection art, a card's illustration)
                let shop_art = self.windows.npc_shop.take_wanted_textures();
                if !shop_art.is_empty() {
                    self.preload_item_icons(shop_art);
                }
                // iOS: the glass quest sheet's icons and pictures
                let quest_art = self.windows.quest_window.take_wanted_textures();
                if !quest_art.is_empty() {
                    self.preload_item_icons(quest_art);
                }
                // sr: the capability handshake (before the Journal, which waits for it)
                self.server_caps_frame();
                // pk: the bells' menu tiles and the porter's state
                self.porter_frame();
                // mF: the Journal's art, sprite and reports to journal.txt
                self.journal_frame();
                // nc: a save or a cloud sync done: one chat line
                self.save_notes();
                self.apply_leftover_wheel();
                if let Some(dirty) = self.windows.hotkey_config_window.take_dirty_bindings() {
                    self.config.emotion_keys = dirty.emotion;
                    self.apply_key_bindings(dirty.interface);
                }
                // the screen opened this frame gets its values before the next
                self.fill_menu_settings();
                self.flush_config(Some(Instant::now()));
                self.retry_select_when_due(Instant::now());
                // s111: Identify all's next item, when due
                self.quick_identify_tick();
                marks.push(("ui", Instant::now()));
                let mut queued = std::mem::take(&mut self.pending_events);
                queued.extend(ui_events);
                self.handle_ui_events(queued, event_loop);
                // fx1 (rv1 B1): a touch-tapped attack skill goes at the monster being fought
                self.touch_cast_resolve();
                marks.push(("ui events", Instant::now()));

                if self.game.session.pending_disconnect_exit {
                    event_loop.exit();
                }
                let now = Instant::now();
                self.fps_log.frame(now);
                self.run_script(now, event_loop);
                let raw_delta = now.duration_since(self.last_frame_instant).as_secs_f32();
                // perf54: not on the TV (its refresh is not the phone's, the one the cadence reads)
                if paced_by_display(self.config.effective_frame_cap()) && !tv::active() {
                    self.cadence.frame(now, now.duration_since(self.last_frame_instant));
                }
                self.lab_stats_frame(now, raw_delta);
                self.last_frame_delta = raw_delta;
                self.last_frame_instant = now;
                // d37d: test only: NOSTALRE_TEST_FRAME_LOAD_MS=N busies each frame N ms (a slow machine's frames)
                // (perf54: the script's `frame_load MS` changes it while the game runs)
                static LOAD: std::sync::Once = std::sync::Once::new();
                LOAD.call_once(|| {
                    let ms = std::env::var("NOSTALRE_TEST_FRAME_LOAD_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
                    script::FRAME_LOAD_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
                });
                let load = script::FRAME_LOAD_MS.load(std::sync::atomic::Ordering::Relaxed);
                if load > 0 {
                    let until = Instant::now() + Duration::from_millis(load);
                    while Instant::now() < until {
                        std::hint::spin_loop();
                    }
                }
                if raw_delta > 0.0 {
                    let instant_fps = 1.0 / raw_delta;
                    self.fps_smoothed = if self.fps_smoothed == 0.0 {
                        instant_fps
                    } else {
                        self.fps_smoothed * 0.9 + instant_fps * 0.1
                    };
                }
                let delta = raw_delta.min(0.1);
                self.run_game_updates(delta, elapsed);
                marks.push(("game updates", Instant::now()));
                self.load_effects_in_background();
                marks.push(("effects bg", Instant::now()));
                self.drain_sound_queue(delta);
                marks.push(("sound", Instant::now()));

                let hovered = self.update_grid_hover();
                let render_list = self.compute_render_list();
                let floor_item_render_list = self.compute_floor_item_render_list(elapsed);
                marks.push(("render lists", Instant::now()));
                let mut cart_render_list = self.compute_cart_render_list();
                cart_render_list.extend(self.compute_falcon_render_list());
                // A stealthed actor the local player can't see is not hoverable or
                // attackable: drop it before hit-testing (self stays out of picking
                // regardless, so its shadow-only self view never enters here).
                let pick_render_list: Vec<RenderEntry> = render_list
                    .iter()
                    .filter(|entry| {
                        self.game.world.entities.get(entry.id).is_none_or(|e| {
                            hidden_render(
                                e.effect_state,
                                self.hidden_viewer_for(entry.id),
                                self.player_clairvoyant(),
                            ) != HiddenRender::Skip
                        })
                    })
                    .copied()
                    .collect();
                self.prune_companion_targets();
                let hover = self.resolve_hover(
                    hovered,
                    &pick_render_list,
                    &floor_item_render_list,
                    ui_any_hovered,
                    ui_any_interactive,
                );
                let cursor = cursor_type_from_hover(
                    &hover,
                    CursorInput {
                        in_game: self.game.session.app_state == AppState::InGame,
                        right_mouse_down: self.input.right_mouse_down,
                        ui_any_hovered,
                        ui_any_interactive_hovered: ui_any_interactive,
                        item_drag_active: nostalre_ui::frame::drag_active(&self.ui_state_cache),
                    },
                    CursorPending {
                        companion_target_armed: self
                            .game
                            .companions
                            .companion_attack_target
                            .iter()
                            .any(Option::is_some),
                        pending_companion_skill: self
                            .game
                            .pending_casts
                            .pending_companion_skill
                            .is_some(),
                        pending_companion_patrol: self
                            .game
                            .pending_casts
                            .pending_companion_patrol
                            .is_some(),
                        capture_targeting: self.game.companions.capture_targeting,
                        pending_skill: self.game.pending_casts.pending_skill_target.is_some(),
                        marriage_targeting: self.game.pending_casts.marriage_targeting,
                    },
                );
                self.game.assets.cursor_animation.set_cursor_type(cursor);
                self.game.hover = hover;

                let hovered_named_id = self
                    .game
                    .hover
                    .target_id()
                    .or(self.game.hover.hovered_player_id)
                    .or(self.game.hover.hovered_self_id);
                let hovered_floor_item_id = self.game.hover.hovered_floor_item_id;
                if let Some(entity_id) = hovered_named_id
                    && let Some(entity) = self.game.world.entities.get_mut(entity_id)
                    && !entity.name_requested
                {
                    entity.name_requested = true;
                    self.channel
                        .send_packet(build_reqname_packet(entity_id, self.active_packetver));
                }
                // iOS: the names shown without a hover (overlay ios_named_entities) are asked for as a hover asks
                if nostalre_resources::platform::handheld() {
                    for id in self.ios_named_entities(hovered_named_id) {
                        if let Some(entity) = self.game.world.entities.get_mut(id)
                            && !entity.name_requested
                        {
                            entity.name_requested = true;
                            self.channel
                                .send_packet(build_reqname_packet(id, self.active_packetver));
                        }
                    }
                }

                let mut cursor_clips =
                    self.build_cursor_sprite_clips(delta, &render_list, &floor_item_render_list);
                let mut lock_cursor_clips = self.build_lock_cursor_clips(delta, &render_list);
                if self.photo_active() {
                    cursor_clips.clear();
                    lock_cursor_clips.clear();
                }

                // d29: photo mode: no names, bars or bubbles over the world
                let world_overlay_calls = if self.photo_active() {
                    Vec::new()
                } else {
                    self.build_world_overlays(&render_list, &floor_item_render_list, hovered_named_id, hovered_floor_item_id)
                };
                let skill_level_calls = self.build_skill_overlay();
                marks.push(("hover+overlays", Instant::now()));

                self.compose_and_render(
                    &render_list,
                    &floor_item_render_list,
                    &cart_render_list,
                    elapsed,
                    delta,
                    cursor_clips,
                    lock_cursor_clips,
                    world_overlay_calls,
                    skill_level_calls,
                    ui_draw_calls,
                    tooltip_draw_calls,
                );

                marks.push(("compose+render", Instant::now()));
                // d29: photo mode: its controls' asks, a captured frame to the host
                let asked = std::mem::take(&mut self.photo_ui);
                self.apply_photo_ui(asked);
                self.photo_after_frame();
                if let Some(ui_ctx) = &mut self.ui_context {
                    ui_ctx.begin_frame();
                }
                // d37: the frame's own work (less the wait for the swapchain image), NOSTALRE_MOVE_TRACE only
                let wait = nostalre_renderer::ACQUIRE_WAIT_US.load(std::sync::atomic::Ordering::Relaxed);
                let total = frame_start.elapsed().as_micros() as u64;
                if move_trace::enabled() {
                    tracing::info!("mvt work us={} wait={wait}", total.saturating_sub(wait));
                }
                self.frame_work_us = total.saturating_sub(wait);
                // hf: the overlay's second (and the log's, while it is shown)
                let slot = self.cadence.refresh.map(|r| r * self.cadence.divisor());
                let iv = Duration::from_secs_f32(self.last_frame_delta.max(0.0));
                if self.frame_stats.frame(iv, total.saturating_sub(wait), wait, slot)
                    && (self.config.fps_overlay || self.game.show_fps)
                    && let (Some(sum), Some(r)) = (self.frame_stats.last, &self.renderer)
                {
                    let screen = (r.device.surface_config.width, r.device.surface_config.height);
                    tracing::info!("frames overlay: {}", sum.lines(self.paced_fps(), screen, r.last_world_size).join(" | "));
                }
                let missed = self.cadence.refresh.is_some_and(|r| {
                    let slot = r * self.cadence.divisor();
                    let iv = Duration::from_secs_f32(self.last_frame_delta);
                    iv > slot + r * 3 / 20 && iv < slot * 4
                });
                self.lab_frame_cost(total.saturating_sub(wait), wait, missed);
                // d37d: a slow frame's phases (the lab, always): which part took the time
                if total.saturating_sub(wait) > 20_000 {
                    let mut at = frame_start;
                    let parts: Vec<String> = marks
                        .iter()
                        .filter_map(|&(name, t)| {
                            let ms = t.duration_since(at).as_secs_f32() * 1000.0;
                            at = t;
                            (ms >= 1.0).then(|| format!("{name} {ms:.0}"))
                        })
                        .collect();
                    tracing::info!(
                        "lab slow frame: {:.0} ms (swapchain wait {:.0}): {}; rest {:.0}",
                        total as f32 / 1000.0,
                        wait as f32 / 1000.0,
                        parts.join(", "),
                        at.elapsed().as_secs_f32() * 1000.0
                    );
                }
            }
            _ => {}
        }
    }

    /// Off screen (Android): the native window is going away, nothing is drawn until resumed.
    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.suspended = true;
        self.flush_config(None);
        // the app may be closed from the background: the hub's picture now
        self.save_player_snapshot();
        if let Some(ctx) = &mut self.ui_context {
            ctx.clear_fingers();
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        // Controller axes, from the vendored winit's Android joystick events. On desktop Motion is the raw
        // mouse (axes 0/1, the left stick's numbers), which would walk the character after the mouse.
        if cfg!(target_os = "android")
            && let winit::event::DeviceEvent::Motion { axis, value } = event
        {
            // and: PlayRO's host reads the controller as a snapshot (input/android_pad.rs)
            if input::android_pad::active() {
                input::android_pad::axis(axis, value);
            } else {
                self.gamepad.axis(axis, value);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let cap = self.config.effective_frame_cap();
        if !paced_by_display(cap) && !cfg!(any(target_os = "ios", target_os = "android")) {
            // hz: a computer or the Deck on the timer: Settings offers Max when the screen goes over 60 Hz
            if self.cadence.refresh_checked.is_none_or(|t| now.duration_since(t) > Duration::from_secs(3)) {
                self.cadence.refresh_checked = Some(now);
                let mhz = self.window.as_ref().and_then(|w| w.current_monitor()).and_then(|m| m.refresh_rate_millihertz());
                nostalre_ui_component::menu::set_high_refresh_available(mhz.is_some_and(|mhz| mhz > 65_000));
            }
        }
        if paced_by_display(cap) {
            // d37d: the screen's refresh (checked every few seconds: the window may move to another screen)
            if self.cadence.refresh_checked.is_none_or(|t| now.duration_since(t) > Duration::from_secs(3)) {
                self.cadence.refresh_checked = Some(now);
                let hz = self
                    .window
                    .as_ref()
                    .and_then(|w| w.current_monitor())
                    .and_then(|m| m.refresh_rate_millihertz())
                    .filter(|&mhz| mhz >= 20_000)
                    // d38b: an iPhone's ProMotion screen reports 120 Hz, but without CADisableMinimumFrameDurationOnPhone
                    // in Info.plist iOS shows the layer at 60 at most. Paced to "every 2 of 120" the next frame was
                    // asked for 15.7 ms after the last began: one that began a little late missed the 60 Hz tick and
                    // waited a whole one (30/60 in turn: a playtester's hitches). mA-4: with the key (the host says so:
                    // `set_promotion`) up to 120, unless Settings › Display › Frame rate is 60 (battery)
                    // hf: Frame rate 60 or 30 caps it at 60 the same way
                    .map(|mhz| if cfg!(target_os = "ios") { mhz.min(ios_refresh_cap_mhz(self.config.effective_frame_cap() != 120)) } else { mhz });
                let refresh = hz.map(|mhz| Duration::from_secs_f64(1000.0 / mhz as f64));
                if refresh != self.cadence.refresh {
                    // d38: a screen of 110 Hz and up: every second refresh from the start (72 fps on 144 Hz, 60 on
                    // 120): at the full rate frames missed refreshes in no order (d37d: 12-44 a second)
                    // mA-4: not a ProMotion iPhone (the player chose 120): its full rate first; the cadence halves it
                    // to 60 only if it keeps missing (perf54: halving only where the result is 50 fps or more)
                    // hz: Frame rate Max: the full rate first there too (halved only if it keeps missing)
                    self.cadence.divisor = if hz.is_some_and(|mhz| mhz >= 110_000) && !cfg!(target_os = "ios") && cap != 120 { 2 } else { 1 };
                    // hf: Frame rate 60 or 30: every refresh(es) that make it, always
                    self.cadence.capped = hz.and_then(|mhz| cap_divisor(mhz, self.config.effective_frame_cap()));
                    tracing::info!(
                        "frames: screen refresh {:?}: every {} refresh(es)",
                        hz.map(|h| h as f32 / 1000.0),
                        self.cadence.divisor()
                    );
                    self.cadence.refresh = refresh;
                    self.cadence.since_change = Some(now);
                }
            }
            // hf: the rate asked of iOS (its display link's preferred rate: ProMotion holds the panel there)
            if let Some(r) = self.cadence.refresh {
                let hz = (1.0 / (r.as_secs_f64() * self.cadence.divisor() as f64)).round() as u32;
                if hz != self.hinted_hz {
                    self.hinted_hz = hz;
                    if let Some(hook) = FRAME_RATE_HOOK.get() {
                        tracing::info!("frames: asking the screen for {hz} fps");
                        hook(hz);
                    }
                }
            }
            // every `divisor` refreshes: the next frame starts a slot (less 1 ms) after the last, so a frame that
            // needs more than one refresh still has the whole slot
            let min = match (self.cadence.refresh, self.cadence.divisor()) {
                // hz: and on a Mailbox present (a computer's Max: the present does not wait), every slot
                (Some(r), d) if d > 1 || !nostalre_resources::platform::handheld() => {
                    (r * d).saturating_sub(Duration::from_millis(1)).max(MIN_FRAME_INTERVAL)
                }
                _ => MIN_FRAME_INTERVAL,
            };
            let due = self.last_frame_instant + min;
            if now >= due {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(due));
            }
            return;
        }
        if now >= self.next_frame {
            // d38: drift-free: the next slot from the last one (restarted from the wake-up it ran at ~57.5 fps)
            // hz: Frame rate 30 on the timer: every second slot
            let interval = if cap == 30 { FRAME_INTERVAL * 2 } else { FRAME_INTERVAL };
            self.next_frame = (self.next_frame + interval).max(now);
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_frame));
    }
}

impl App {
    /// iOS: a finger held still on the UI for 0.4 s is the right click a touch screen lacks (an item's info in the
    /// shop, the inventory, storage); one that moves first is a drag, never a right click
    fn ios_long_press_frame(&mut self) {
        let Some(ctx) = &mut self.ui_context else {
            return;
        };
        if !ctx.mouse_down || !self.input.ui_hovered {
            self.ios_long_press = None;
            return;
        }
        let (x, y) = (ctx.mouse_x, ctx.mouse_y);
        match self.ios_long_press {
            None => self.ios_long_press = Some((Instant::now(), x, y, false)),
            Some((at, x0, y0, fired)) => {
                if (x - x0).abs() > 8.0 || (y - y0).abs() > 8.0 {
                    self.ios_long_press = Some((at, x0, y0, true));
                } else if !fired && at.elapsed() >= Duration::from_millis(400) {
                    ctx.mouse_right_clicked = true;
                    self.ios_long_press = Some((at, x0, y0, true));
                    tracing::info!("long press at {x:.0}, {y:.0}: a right click (item info)");
                }
            }
        }
    }

    /// iOS: the textures loaded and failed once in a map (a port's check that the game's art is all there)
    fn report_ios_art(&mut self) {
        let in_game = self.game.session.app_state == AppState::InGame;
        match self.ios_art_report {
            None if in_game => self.ios_art_report = Some(Instant::now() + Duration::from_secs(15)),
            Some(_) if !in_game => self.ios_art_report = None,
            Some(at) if Instant::now() >= at => {
                let (loaded, failed) = nostalre_renderer::texture::texture_counts();
                tracing::info!(
                    "art in {}: {loaded} texture file(s) loaded, {failed} missing or undecodable (the warnings above)",
                    self.game.session.current_map.as_deref().unwrap_or("?")
                );
                self.ios_art_report = Some(Instant::now() + Duration::from_secs(3600));
            }
            _ => {}
        }
    }
}


fn pick_account_background(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let idx = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize)
        .unwrap_or(0)
        % paths.len();
    Some(paths[idx].clone())
}

/// config.json from the working directory, then the game until the window closes. Logging is the caller's.
/// The host's way out of the game (iOS, d14): Exit Game calls it after the client saved its own state. An iOS app
/// cannot end its UIKit run loop, so the host saves the character, stops the in-app servers and ends the process.
static EXIT_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

pub use tv::{TvState, set_tv, set_tv_cast};
/// d29: the host's photo saver (photo mode)
pub use photo::set_photo_hook;
/// The handheld profile (iOS always; another host turns it on with `platform::set_handheld`)
pub use nostalre_resources::platform;
/// d36: the move lab's direction walk (the host's map server)
pub use input::gamepad::move_lab::set_walk_dir_hook;
/// rs: Play online: the host's side (iOS: its servers started on demand, the cloud save paused)
pub use remote::{LocalServers, RemoteHooks, SecretHooks, remote_active, set_remote_hooks, set_secret_hooks};
pub use combat_feel::set_phone_haptics;
/// and: an Android controller's snapshot, for PlayRO's Android host's pad source (input/android_pad.rs)
pub use input::android_pad::snapshot as android_pad_snapshot;
pub use input::pad::{PadHaptic, PadKind, PadSnapshot, buttons as pad_buttons, set_haptics, set_pad_source, set_start_in_controller_mode};

/// mac/host, windows/host, linux/host: the host's filter of real window events (once, before `run`); `Some(events)` replaces the
/// event
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
static EVENT_FILTER: std::sync::OnceLock<fn(&WindowEvent) -> Option<Vec<WindowEvent>>> = std::sync::OnceLock::new();

/// mac/host, windows/host: sets the filter (its mouse as a finger); the game's own synthetic events never pass through it
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub fn set_event_filter(filter: fn(&WindowEvent) -> Option<Vec<WindowEvent>>) {
    let _ = EVENT_FILTER.set(filter);
}

/// kbm (playtest: "an option to switch back and forth between the classic UI and the new UI"): a desktop host's handheld
/// profile at launch, before `platform::set_handheld`: NOSTALRE_HANDHELD (0: the classic desktop UI) when it is set,
/// else Settings › Display › Interface as the game saved it in `config_json` (Classic: off), else on (New)
pub fn interface_handheld(config_json: &std::path::Path) -> bool {
    let env = std::env::var("NOSTALRE_HANDHELD").ok();
    let text = std::fs::read_to_string(config_json).ok();
    handheld_choice(env.as_deref(), text.as_deref())
}

/// kbm: `interface_handheld`'s choice from the variable's value and config.json's text
fn handheld_choice(env: Option<&str>, config_json: Option<&str>) -> bool {
    if let Some(v) = env {
        return v != "0";
    }
    let classic = config_json
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .and_then(|v| v.get("classic_interface").and_then(serde_json::Value::as_bool))
        .unwrap_or(false);
    !classic
}

#[cfg(test)]
mod interface_tests {
    #[test]
    fn the_variable_wins_then_the_saved_interface_then_new() {
        use super::handheld_choice as h;
        assert!(h(None, None));
        assert!(h(None, Some("not json")));
        assert!(h(None, Some(r#"{"classic_interface": false}"#)));
        assert!(!h(None, Some(r#"{"classic_interface": true}"#)));
        assert!(h(Some("1"), Some(r#"{"classic_interface": true}"#)));
        assert!(!h(Some("0"), Some(r#"{"classic_interface": false}"#)));
    }
}

/// pA2: when the last forced save reached the database (`save_status::last_saved()`: "hh:mm"), noted by the host
pub use nostalre_game::save_status;
/// pF2: the device's clock and battery for the menu's header, from the host (`device_status::set_device_hooks`)
pub use nostalre_game::device_status;

/// pA2: the host's save when the game's window loses focus (Mac, Deck: minimized, another app in front); at most
/// once every `FOCUS_SAVE_EVERY`, only in game
static FOCUS_LOST_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Sets the host's focus-lost save (once, before `run`)
pub fn set_focus_lost_hook(hook: fn()) {
    let _ = FOCUS_LOST_HOOK.set(hook);
}

pub(crate) fn focus_lost_hook() -> Option<fn()> {
    FOCUS_LOST_HOOK.get().copied()
}

/// Sets the host's exit (once, before `run`); without it Exit Game asks the server to disconnect as upstream does
impl App {
    /// fe: at launch, the window not yet at its size and turn (see RedrawRequested): the first size (winit's
    /// default) for up to 0.6 s, an upright surface outside the game (the account screens turn to landscape) for 3 s
    fn launch_layout_pending(&self) -> bool {
        let t = self.start_time.elapsed();
        let upright = self.ui_context.as_ref().is_some_and(|c| c.screen_height > c.screen_width);
        (self.surface_sizes < 2 && t < Duration::from_millis(600))
            || (upright
                && self.game.session.app_state != AppState::InGame
                && !script::flag("NOSTALRE_PORTRAIT_ALWAYS")
                && t < Duration::from_secs(3))
    }
}

/// fe: where the game files go, said as the player finds the place: the Files app's folder on iOS, else the folder
fn game_files_place(install_dir: Option<&str>) -> String {
    if cfg!(target_os = "ios") {
        "Files > On My iPhone > PlayRO > nostalRE".to_string()
    } else {
        install_dir.map_or_else(|| "the game folder".to_string(), |d| d.to_string())
    }
}

/// ai: the "Game files needed" sheet's title and paragraphs from the host (Linux: no native message box; the window
/// says which download is missing or too old). Without it the sheet says where to copy the game folder (fe)
static GAME_FILES_NOTICE: std::sync::OnceLock<(String, Vec<String>)> = std::sync::OnceLock::new();

/// Sets the sheet's text (once, before `run`); shown only when the game files are missing (no `grf_paths`, or the
/// first cannot be opened), so a host that finds them too old leaves `grf_paths` empty
pub fn set_game_files_notice(title: &str, paragraphs: Vec<String>) {
    let _ = GAME_FILES_NOTICE.set((title.to_string(), paragraphs));
}

pub fn set_exit_hook(hook: fn()) {
    let _ = EXIT_HOOK.set(hook);
}

pub(crate) fn exit_hook() -> Option<fn()> {
    EXIT_HOOK.get().copied()
}

/// d26 (TODO 14): the host's way to the embedded map server's hypothetical equip (gear comparison's totals)
static COMPARE_HOOK: std::sync::OnceLock<nostalre_game::compare::CompareHook> = std::sync::OnceLock::new();

pub use nostalre_game::compare::{CompareHook, CompareResult, CompareSpec, StatusTotals};
/// mH-3: the host's store for each character's gear sets
pub use loadouts::{LoadoutHooks, set_loadout_hooks};

/// Sets the host's comparison hook (once, before `run`); without it the cards show no before/after totals
pub fn set_compare_hook(hook: CompareHook) {
    let _ = COMPARE_HOOK.set(hook);
}

pub(crate) fn compare_hook() -> Option<CompareHook> {
    // rs: the host's map server is not the one the game plays on while on a remote server
    COMPARE_HOOK.get().copied().filter(|_| !remote::remote_active())
}

/// d29: the host is stopping its servers to quit: a dropped connection is not reconnected
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_quitting() {
    QUITTING.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn quitting() -> bool {
    QUITTING.load(std::sync::atomic::Ordering::Relaxed)
}

/// d28: what the host's save export/import says back
#[derive(Debug, Clone, PartialEq)]
pub enum SaveNews {
    /// A line for the player (the chat's system line)
    Message(String),
    /// A save was picked and checked: (what it is); the player confirms the import
    ImportReady(String),
}

/// d28: the host's save export and import (Settings → Save data)
#[derive(Clone, Copy)]
pub struct SaveHooks {
    pub export: fn(),
    pub import: fn(),
    pub commit: fn(),
    pub poll: fn() -> Option<SaveNews>,
}

static SAVE_HOOKS: std::sync::OnceLock<SaveHooks> = std::sync::OnceLock::new();

/// Sets the host's save hooks (once, before `run`): Settings shows Export save / Import save
pub fn set_save_hooks(hooks: SaveHooks) {
    let _ = SAVE_HOOKS.set(hooks);
    nostalre_ui_component::menu::set_save_data_available(true);
}

pub(crate) fn save_hooks() -> Option<SaveHooks> {
    // rs: on a remote server the save is that server's
    SAVE_HOOKS.get().copied().filter(|_| !remote::remote_active())
}

/// d31: the host's cloud save (Settings › Gameplay › Cloud save): what Settings shows and changes
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CloudSettings {
    pub enabled: bool,
    pub url: String,
    pub token: String,
    pub device: String,
}

/// d31: the host's cloud save hooks; `question` / `answer`: a yes/no it asks the player (the confirm dialog)
#[derive(Clone, Copy)]
pub struct CloudHooks {
    pub settings: fn() -> CloudSettings,
    pub set: fn(CloudSettings),
    pub sync_now: fn(),
    pub status: fn() -> String,
    pub question: fn() -> Option<(u32, String)>,
    pub answer: fn(u32, bool),
}

static CLOUD_HOOKS: std::sync::OnceLock<CloudHooks> = std::sync::OnceLock::new();

/// Sets the host's cloud save hooks (once, before `run`): Settings › Gameplay shows Cloud save
pub fn set_cloud_hooks(hooks: CloudHooks) {
    let _ = CLOUD_HOOKS.set(hooks);
    nostalre_ui_component::menu::set_cloud_available(true);
}

pub(crate) fn cloud_hooks() -> Option<CloudHooks> {
    // rs: the cloud save is this device's single-player save: off while on a remote server
    CLOUD_HOOKS.get().copied().filter(|_| !remote::remote_active())
}

/// d27 (TODO 15b/c): the host's way to the map server's matchup and stat preview
static QUERY_HOOKS: std::sync::OnceLock<nostalre_game::server_query::QueryHooks> = std::sync::OnceLock::new();

pub use nostalre_game::server_query::{Hook as QueryHook, MatchupResult, QueryHooks, StatPreview};

/// Sets the host's query hooks (once, before `run`)
pub fn set_query_hooks(hooks: QueryHooks) {
    let _ = QUERY_HOOKS.set(hooks);
}

pub(crate) fn query_hooks() -> Option<QueryHooks> {
    // rs: matchup, stat preview and auto-loot ask the host's map server: not the remote one's
    QUERY_HOOKS.get().copied().filter(|_| !remote::remote_active())
}

pub fn run(event_loop: EventLoop<()>) {
    let config = Config::load_or_default("config.json");
    nostalre_profiling::debug::init(
        config.debug.trace_packet,
        config.debug.trace_effects,
        config.debug.trace_input,
        config.debug.trace_texture_load,
        config.debug.trace_sprite_scale,
    );

    let mut app = App::new(config);
    event_loop.run_app(&mut app).unwrap();
    // every way out of the game (the window closed, Exit, a script's end) leaves the world here
    app.save_player_snapshot();
}

fn init_logging<W>(writer: W)
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(writer)
        // Android keeps the library loaded between game sessions: the second run finds it set up
        .try_init()
        .ok();
}

pub fn desktop_main() {
    init_logging(std::io::stdout);
    run(EventLoop::new().unwrap());
}

/// Entry point when Android's NativeActivity loads the library (Ragnarok Solo's game screen). The app writes
/// config.json into the activity's internal data directory first, and the log goes to client.log next to it.
#[cfg(all(target_os = "android", feature = "android-entry"))]
#[unsafe(no_mangle)]
fn android_main(app: winit::platform::android::activity::AndroidApp) {
    use winit::platform::android::EventLoopBuilderExtAndroid;

    // a panic must end the ":game" process too, or the next game session finds winit's event loop taken; one
    // in packet dispatch is caught there and only drops the packet
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        if !nostalre_network::panic_is_guarded() {
            std::process::exit(1);
        }
    }));

    if let Some(dir) = app.internal_data_path() {
        let _ = std::env::set_current_dir(&dir);
        // env.txt (KEY=VALUE lines, optional): WGPU_BACKEND, RUST_LOG... for a device without a shell to set them
        if let Ok(text) = std::fs::read_to_string(dir.join("env.txt")) {
            for (key, value) in text.lines().filter_map(|line| line.trim().split_once('=')) {
                // SAFETY: before the game starts a thread. Android's own threads already run, but none of them
                // reads these variables; set_var races only with a concurrent getenv of the same environment.
                unsafe { std::env::set_var(key.trim(), value.trim()) };
            }
        }
        if let Ok(log) = std::fs::File::create(dir.join("client.log")) {
            init_logging(std::sync::Mutex::new(log));
        }
    }
    run(EventLoop::builder().with_android_app(app).build().unwrap());
    // winit allows one event loop per process: the activity runs in its own (":game"), ended with the game
    std::process::exit(0);
}
