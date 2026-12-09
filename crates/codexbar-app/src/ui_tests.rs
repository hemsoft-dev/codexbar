//! Headless UI integration tests: the real dashboard in an in-process test window, driven by GPUI events.
//! Nothing here opens a desktop window, sends OS input or changes focus outside the test.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codexbar_store::credentials::{CredentialError, CredentialStore, MemoryCredentialStore};
use gpui_kit::component::Root;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, InputEvent as _, Modifiers, ScrollDelta, ScrollWheelEvent,
    TestAppContext, point, px, size,
};

use crate::dashboard::{Dashboard, DashboardView, DataSource};
use crate::notifications::RecordingNotifier;
use crate::settings_hub::SettingsHub;
use crate::{theme, zoom};

/// A settings folder for one test, removed when the test ends.
struct TempSettings(PathBuf);

impl TempSettings {
    fn new(name: &str, json: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("codexbar-ui-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json).unwrap();
        Self(dir)
    }

    fn zoom_on_disk(&self) -> Option<f64> {
        let text = std::fs::read_to_string(self.0.join("settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        json.get("zoomLevel").and_then(serde_json::Value::as_f64)
    }
}

impl Drop for TempSettings {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Makes the settings file impossible to save until dropped. On Windows a read-only file can't be replaced. On macOS
/// and Linux it can (replacing needs only its folder), so a folder takes the place of the save's temporary file.
struct Unsavable {
    settings: PathBuf,
    #[cfg(windows)]
    writable: std::fs::Permissions,
}

impl Unsavable {
    fn new(settings: &TempSettings) -> Self {
        let file = settings.0.join("settings.json");
        #[cfg(windows)]
        {
            let writable = std::fs::metadata(&file).unwrap().permissions();
            let mut read_only = writable.clone();
            read_only.set_readonly(true);
            std::fs::set_permissions(&file, read_only).unwrap();
            Self {
                settings: file,
                writable,
            }
        }
        #[cfg(not(windows))]
        {
            std::fs::create_dir(file.with_extension("json.tmp")).unwrap();
            Self { settings: file }
        }
    }
}

impl Drop for Unsavable {
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = std::fs::set_permissions(&self.settings, self.writable.clone());
        #[cfg(not(windows))]
        let _ = std::fs::remove_dir(self.settings.with_extension("json.tmp"));
    }
}

/// Opens the demo dashboard the way `main` does, with settings from `settings`.
fn open_dashboard(cx: &mut TestAppContext, settings: &TempSettings) -> (AnyWindowHandle, Entity<Dashboard>) {
    open_dashboard_sized(cx, settings, size(px(1440.), px(960.)))
}

/// `open_dashboard` with a window of `window_size`, such as one wide enough for the wide usage table (#195).
fn open_dashboard_sized(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    window_size: gpui_kit::Size<gpui_kit::Pixels>,
) -> (AnyWindowHandle, Entity<Dashboard>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        // Dialogs slide in over real time; a slow machine would click a button mid-slide and miss it.
        cx.set_reduce_motion(true);
        theme::init(cx);
        SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default()));
        crate::prefs_hub::PrefsHub::init(cx, &settings.0);
        zoom::init(cx);
        if cx.try_global::<crate::notifications::Notifications>().is_none() {
            // Demo data never persists alert state; tests that check the file install their own notifier.
            crate::notifications::Notifications::init(cx, Arc::new(RecordingNotifier::default()), false);
        }
    });
    let mut dashboard = None;
    let handle = cx.open_window(window_size, |window, cx| {
        let view = cx.new(|cx| Dashboard::new(DataSource::Demo, window, cx));
        dashboard = Some(view.clone());
        Root::new(view, window, cx)
    });
    let handle: AnyWindowHandle = handle.into();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (handle, dashboard.unwrap())
}

fn press(cx: &mut TestAppContext, handle: AnyWindowHandle, key: &str) {
    cx.update_window(handle, |_, window, cx| window.press(key, cx)).unwrap();
    cx.run_until_parked();
}

/// One Ctrl+wheel (Command+wheel on macOS) event at the middle of the window. The test helpers' `scroll` sends no
/// modifiers.
fn wheel(cx: &mut TestAppContext, handle: AnyWindowHandle, delta: ScrollDelta, zoom: bool) {
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            ScrollWheelEvent {
                position: point(px(720.), px(480.)),
                delta,
                modifiers: if zoom {
                    Modifiers::secondary_key()
                } else {
                    Modifiers::default()
                },
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn level(cx: &mut TestAppContext) -> f64 {
    cx.update(|cx| zoom::level(cx))
}

#[gpui_kit::test]
fn keyboard_shortcuts_step_and_reset_zoom(cx: &mut TestAppContext) {
    let settings = TempSettings::new("keys", r#"{ "zoomLevel": 1.0 }"#);
    let (handle, _) = open_dashboard(cx, &settings);
    assert_eq!(level(cx), 1.0);

    press(cx, handle, "secondary-=");
    press(cx, handle, "secondary-=");
    assert_eq!(level(cx), 1.2);
    press(cx, handle, "secondary--");
    assert_eq!(level(cx), 1.1);
    press(cx, handle, "secondary-0");
    assert_eq!(level(cx), 1.0);
}

#[gpui_kit::test]
fn ctrl_wheel_zooms_and_plain_wheel_does_not(cx: &mut TestAppContext) {
    let settings = TempSettings::new("wheel", r#"{ "zoomLevel": 1.0 }"#);
    let (handle, _) = open_dashboard(cx, &settings);
    // Pixel deltas don't depend on the machine's lines-per-notch setting: 50 px is one step.
    let pixels = |y: f32| ScrollDelta::Pixels(point(px(0.), px(y)));

    wheel(cx, handle, pixels(50.), false);
    assert_eq!(level(cx), 1.0, "a wheel without Ctrl scrolls instead of zooming");

    wheel(cx, handle, pixels(50.), true);
    wheel(cx, handle, pixels(50.), true);
    assert_eq!(level(cx), 1.2);
    wheel(cx, handle, pixels(-50.), true);
    assert_eq!(level(cx), 1.1);
}

#[gpui_kit::test]
fn zoom_is_saved_after_input_settles(cx: &mut TestAppContext) {
    let settings = TempSettings::new("save", r#"{ "zoomLevel": 1.0 }"#);
    let (handle, _) = open_dashboard(cx, &settings);

    press(cx, handle, "secondary-=");
    assert_eq!(settings.zoom_on_disk(), Some(1.0), "the save waits for input to settle");
    cx.executor().advance_clock(Duration::from_millis(700));
    cx.run_until_parked();
    assert_eq!(settings.zoom_on_disk(), Some(1.1));
}

#[gpui_kit::test]
fn pending_zoom_is_saved_on_quit(cx: &mut TestAppContext) {
    let settings = TempSettings::new("quit", r#"{ "zoomLevel": 1.0 }"#);
    let (handle, _) = open_dashboard(cx, &settings);

    press(cx, handle, "secondary-=");
    cx.update(|cx| cx.shutdown());
    assert_eq!(settings.zoom_on_disk(), Some(1.1));
}

#[gpui_kit::test]
fn view_tabs_switch_views_by_click_and_keyboard(cx: &mut TestAppContext) {
    let settings = TempSettings::new("tabs", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let view = |cx: &mut TestAppContext| cx.update(|cx| dashboard.read(cx).view());

    cx.update_window(handle, |_, window, cx| {
        assert_eq!(window.find(("view-tab", 0usize)).selected(), Some(true));
        assert_eq!(window.find(("view-tab", 1usize)).selected(), Some(false));
        window.click(("view-tab", 1usize), cx);
    })
    .unwrap();
    assert_eq!(view(cx), DashboardView::Spend);

    // Keyboard: the arrow keys move between tabs and switch views, wrapping at the ends; Home and End jump.
    let focused = |cx: &mut TestAppContext, ix: usize| {
        cx.update_window(handle, |_, window, _| window.find(("view-tab", ix)).focused())
            .unwrap()
    };
    assert_eq!(focused(cx, 1), Some(true), "clicking a tab focuses it");
    press(cx, handle, "right");
    assert_eq!(view(cx), DashboardView::History);
    assert_eq!(focused(cx, 2), Some(true));
    press(cx, handle, "right");
    assert_eq!(view(cx), DashboardView::Usage);
    press(cx, handle, "left");
    assert_eq!(view(cx), DashboardView::History);
    press(cx, handle, "home");
    assert_eq!(view(cx), DashboardView::Usage);
    assert_eq!(focused(cx, 0), Some(true));
    press(cx, handle, "end");
    assert_eq!(view(cx), DashboardView::History);
    press(cx, handle, "ctrl-left");
    assert_eq!(view(cx), DashboardView::History, "modified arrows don't switch views");

    // Tab leaves the tab row instead of visiting every tab.
    press(cx, handle, "tab");
    assert!((0..3).all(|ix| focused(cx, ix) == Some(false)));
    // Shift+Tab comes back to the selected tab, not the last one in the row.
    press(cx, handle, "shift-tab");
    assert_eq!(focused(cx, 2), Some(true));
}

#[gpui_kit::test]
fn failed_save_reloads_from_the_injected_folder(cx: &mut TestAppContext) {
    let settings = TempSettings::new("reload", r#"{ "zoomLevel": 1.3 }"#);
    open_dashboard(cx, &settings);
    // Hold the shared write lock the way another writer would, so the save fails with Busy and the hub reloads.
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(0);
    }
    let _lock = options.open(settings.0.join("settings.write.lock")).unwrap();
    #[cfg(not(windows))]
    _lock.try_lock().unwrap();

    let result = cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.set_zoom_level(2.0);
            Ok(())
        })
    });
    assert_eq!(result, Err(codexbar_store::settings::SettingsError::Busy));
    let reloaded = cx.update(|cx| SettingsHub::global(cx).settings().zoom_level());
    assert_eq!(reloaded, 1.3, "the reload reads the test's folder, not ~/.codexbar");
    assert_eq!(settings.zoom_on_disk(), Some(1.3));
}

// A settings file that can't be parsed makes Settings read-only instead of loading as empty and being saved over (#314).
#[gpui_kit::test]
fn an_unparseable_settings_file_is_read_only_and_never_saved_over(cx: &mut TestAppContext) {
    let unparseable = r#"{ "accountConfigurationVersion": 2, "accounts": [], }"#;
    let settings = TempSettings::new("unparseable", unparseable);
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let (read_only, notice) =
        cx.update(|cx| (SettingsHub::global(cx).is_read_only(), SettingsHub::global(cx).notice()));
    assert!(read_only);
    assert!(notice.is_some_and(|notice| notice.contains("can't be read")));
    let result = cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.set_zoom_level(2.0);
            Ok(())
        })
    });
    assert_eq!(result, Err(codexbar_store::settings::SettingsError::Unreadable));
    assert_eq!(
        std::fs::read_to_string(settings.0.join("settings.json")).unwrap(),
        unparseable
    );
}

#[gpui_kit::test]
fn the_title_bar_shows_the_version_on_every_view(cx: &mut TestAppContext) {
    let settings = TempSettings::new("title-version", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let expected = format!("CodexBar {}", crate::version::current());
    let native = gpui_kit::VisualTestContext::from_window(handle, cx).window_title();
    assert_eq!(
        native.as_deref(),
        Some(expected.as_str()),
        "the taskbar and Alt+Tab show it too"
    );
    assert!(
        crate::version::current().starts_with(&crate::version_scheme::package_style(env!("CARGO_PKG_VERSION"), None))
    );
    for view in [
        DashboardView::Usage,
        DashboardView::Spend,
        DashboardView::History,
        DashboardView::Settings,
    ] {
        cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(view, cx)));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        assert!(visible(cx, handle, "app-version"), "{view:?} shows the version");
        assert_eq!(
            label(cx, handle, "app-version").as_deref(),
            Some(expected.as_str()),
            "{view:?}"
        );
    }
}

fn label(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &'static str) -> Option<String> {
    cx.update_window(handle, |_, window, _| {
        window.try_find(id).and_then(|found| found.label().map(str::to_owned))
    })
    .unwrap()
}

fn visible(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(handle, |_, window, _| {
        window.try_find(id).is_some_and(|found| found.visible())
    })
    .unwrap()
}

fn click(cx: &mut TestAppContext, handle: AnyWindowHandle, id: impl Into<gpui_kit::ElementId>) {
    let id = id.into();
    cx.update_window(handle, |_, window, cx| window.click(id, cx)).unwrap();
    cx.run_until_parked();
}

fn open_history(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    click(cx, handle, ("view-tab", 2usize));
}

fn hidden_on_disk(settings: &TempSettings) -> serde_json::Value {
    let text = std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap()["hiddenHistory"].clone()
}

#[gpui_kit::test]
fn history_view_shows_summary_and_chart_for_the_selected_account(cx: &mut TestAppContext) {
    let settings = TempSettings::new("history", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    open_history(cx, handle);

    let (view, _) = cx.update(|cx| dashboard.read(cx).history_parts());
    let shown = cx.update(|cx| view.read(cx).shown()).unwrap();
    // The Usage view's selection (the most urgent account) carries over.
    assert_eq!(shown, ("codex-personal".to_owned(), "5-hour-window".to_owned()));

    let chart = label(cx, handle, "history-chart-region").unwrap();
    assert!(
        chart.starts_with("5-hour window history, last 7 days. Latest 91%"),
        "{chart}"
    );
    assert!(chart.contains("Low ") && chart.contains("samples"), "{chart}");
    let readout = label(cx, handle, "history-readout").unwrap();
    assert!(
        readout.ends_with("91%"),
        "the readout starts on the latest point: {readout}"
    );
}

#[gpui_kit::test]
fn history_chart_points_can_be_read_with_the_keyboard(cx: &mut TestAppContext) {
    let settings = TempSettings::new("history-keys", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    open_history(cx, handle);

    let latest = label(cx, handle, "history-readout").unwrap();
    click(cx, handle, "history-chart-region");
    let focused = cx
        .update_window(handle, |_, window, _| window.find("history-chart-region").focused())
        .unwrap();
    assert_eq!(focused, Some(true));

    press(cx, handle, "left");
    let previous = label(cx, handle, "history-readout").unwrap();
    assert_ne!(previous, latest, "Left moves to the previous point");
    press(cx, handle, "home");
    let first = label(cx, handle, "history-readout").unwrap();
    assert_ne!(first, previous);
    press(cx, handle, "end");
    assert_eq!(label(cx, handle, "history-readout").unwrap(), latest);
    press(cx, handle, "ctrl-left");
    assert_eq!(
        label(cx, handle, "history-readout").unwrap(),
        latest,
        "modified keys are left alone"
    );
}

#[gpui_kit::test]
fn history_metric_and_range_can_be_changed(cx: &mut TestAppContext) {
    let settings = TempSettings::new("history-controls", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    open_history(cx, handle);
    let (view, _) = cx.update(|cx| dashboard.read(cx).history_parts());

    click(cx, handle, ("history-metric", 1usize));
    let shown = cx.update(|cx| view.read(cx).shown()).unwrap();
    assert_eq!(shown.1, "weekly");
    let week = label(cx, handle, "history-chart-region").unwrap();
    assert!(week.starts_with("Weekly history, last 7 days."), "{week}");

    click(cx, handle, ("history-range", 0usize));
    let day = label(cx, handle, "history-chart-region").unwrap();
    assert!(day.starts_with("Weekly history, last 24 hours."), "{day}");
}

#[gpui_kit::test]
fn hiding_history_keeps_the_data_and_is_saved(cx: &mut TestAppContext) {
    let settings = TempSettings::new("history-hide", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    open_history(cx, handle);
    let (_, history) = cx.update(|cx| dashboard.read(cx).history_parts());
    let before = history.lock().unwrap().len();

    click(cx, handle, "history-show");
    assert_eq!(hidden_on_disk(&settings), serde_json::json!(["codex-personal"]));
    assert!(
        label(cx, handle, "history-chart-region").is_none(),
        "the chart is replaced"
    );
    assert!(visible(cx, handle, "history-empty"));
    assert_eq!(history.lock().unwrap().len(), before, "hiding deletes nothing");

    click(cx, handle, "history-show");
    assert!(label(cx, handle, "history-chart-region").is_some());
    assert_eq!(hidden_on_disk(&settings), serde_json::json!([]));
}

#[gpui_kit::test]
fn history_view_handles_empty_and_single_sample_series(cx: &mut TestAppContext) {
    use codexbar_core::demo::demo_accounts;
    use codexbar_store::HistoryStore;
    use codexbar_store::summary::Point;
    use std::sync::Mutex;

    let settings = TempSettings::new("history-edge", "{}");
    cx.update(|cx| {
        gpui_kit::init(cx);
        // Dialogs slide in over real time; a slow machine would click a button mid-slide and miss it.
        cx.set_reduce_motion(true);
        theme::init(cx);
        crate::prefs_hub::PrefsHub::init(cx, &settings.0);
    });
    let now = chrono::Utc::now();
    let accounts = demo_accounts(now, &chrono::Local);
    let history = Arc::new(Mutex::new(HistoryStore::in_memory(chrono::Duration::days(30))));
    let mut view = None;
    let handle = cx.open_window(size(px(1200.), px(800.)), |window, cx| {
        let entity = cx.new(|cx| crate::history_view::HistoryView::new(history.clone(), cx));
        view = Some(entity.clone());
        Root::new(entity, window, cx)
    });
    let handle: AnyWindowHandle = handle.into();
    let view = view.unwrap();
    cx.update(|cx| view.update(cx, |view, cx| view.set_accounts(accounts.clone(), None, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // No samples: an explanation, no chart, no zeros.
    assert!(label(cx, handle, "history-chart-region").is_none());
    assert!(visible(cx, handle, "history-empty"));

    // One sample: shown as a value and described as the only sample.
    history.lock().unwrap().insert_points(
        "codex-personal",
        "5-hour-window",
        &[Point::new(now - chrono::Duration::minutes(10), 0.4)],
    );
    cx.update(|cx| view.update(cx, |_, cx| cx.notify()));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let chart = label(cx, handle, "history-chart-region").unwrap();
    assert!(chart.ends_with("Latest 40%. Only one sample so far."), "{chart}");
}

#[gpui_kit::test]
fn a_used_up_window_with_credits_shows_the_credits_with_no_pill(cx: &mut TestAppContext) {
    let settings = TempSettings::new("credits-row", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    assert!(
        label(cx, handle, "provider-badge-codex-team").is_some(),
        "the table shows the account"
    );
    // The demo's team account: weekly at 100%, 18,400 credits left of a 50,000 start.
    assert_eq!(
        label(cx, handle, "used-codex-team").as_deref(),
        Some("50,000 credits: 18,400 left")
    );
    assert_eq!(
        label(cx, handle, "progress-cell-codex-team").as_deref(),
        Some("63% used")
    );
    assert!(label(cx, handle, "severity-tag-codex-team").is_none(), "no pill");
}

#[gpui_kit::test]
fn the_day_card_plots_the_week_as_a_line_or_says_there_is_no_history(cx: &mut TestAppContext) {
    use crate::handoff::FocusRequest;
    let settings = TempSettings::new("day-line", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    // The X Subscription demo account has no requests by hour, so its third card is Usage by day (#180): a line
    // through seven marked points in the headline's unit.
    let request = FocusRequest {
        account: "x-subscription".into(),
        metric: None,
    };
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&request, cx)));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let plot = label(cx, handle, "focus-days-plot").unwrap();
    assert!(plot.starts_with("Usage by day: "), "{plot}");
    assert_eq!(plot.matches(", ").count(), 6, "seven days: {plot}");
    assert!(plot.ends_with('%'), "a share headline reads in percent: {plot}");
    assert!(label(cx, handle, "focus-days-empty").is_none());
}

#[gpui_kit::test]
fn the_day_card_keeps_its_empty_state_until_history_exists(cx: &mut TestAppContext) {
    let settings = TempSettings::new("day-line-empty", "{}");
    let dashboard = open_live(
        cx,
        &settings,
        vec![FakeProvider::new(Provider::Codex, "codex", Some(0.5))],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(shown_ids(cx, &dashboard), ["codex"]);
    // One fetch is one stored point; the card needs two days before it plots.
    assert_eq!(
        label(cx, handle, "focus-days-empty").as_deref(),
        Some("No daily usage yet; it appears once history is stored")
    );
    assert!(label(cx, handle, "focus-days-plot").is_none());
}

#[gpui_kit::test]
fn the_share_ring_leads_the_second_card(cx: &mut TestAppContext) {
    use crate::handoff::FocusRequest;
    let settings = TempSettings::new("share-ring", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let focus = |cx: &mut TestAppContext, account: &str| {
        let request = FocusRequest {
            account: account.into(),
            metric: None,
        };
        cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&request, cx)));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };

    // The personal account's 5-hour window leads, so the ring shows the weekly share after it, with its pace (#174).
    focus(cx, "codex-personal");
    let ring = label(cx, handle, "focus-share").unwrap();
    assert!(
        ring.starts_with("Weekly: 47% used, ") && ring.contains("% at reset"),
        "{ring}"
    );

    // The team account's credits lead (#150); the ring shows the used-up weekly window, which they carry.
    focus(cx, "codex-team");
    assert_eq!(
        label(cx, handle, "focus-share").as_deref(),
        Some("Weekly: 100% used, covered by credits")
    );
}

#[gpui_kit::test]
fn a_used_up_window_without_credits_is_blocked_with_no_pill(cx: &mut TestAppContext) {
    let settings = TempSettings::new("credits-none", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    assert!(
        label(cx, handle, "provider-badge-codex-work").is_some(),
        "the table shows the account"
    );
    assert_eq!(label(cx, handle, "used-codex-work").as_deref(), Some("Weekly: 100%"));
    assert_eq!(
        label(cx, handle, "progress-cell-codex-work").as_deref(),
        Some("100% used, limit reached"),
        "used up with no pace: the bar says the limit is reached (#234)"
    );
    assert!(
        label(cx, handle, "severity-tag-codex-work").is_none(),
        "no pill at 100%"
    );
    // Below 100% the pill stays: the personal account's 5-hour window at 91% is about to run out.
    assert_eq!(
        label(cx, handle, "severity-tag-codex-personal").as_deref(),
        Some("Limit soon")
    );
    let blocked = cx.update(|_| {
        codexbar_core::demo::demo_accounts(chrono::Utc::now(), &chrono::Local)
            .into_iter()
            .find(|account| account.id().as_str() == "codex-work")
            .unwrap()
            .assess(chrono::Utc::now())
    });
    assert_eq!(blocked.severity(), codexbar_core::Severity::LimitSoon, "still blocked");
}

#[gpui_kit::test]
fn table_trend_shows_compact_history_until_hidden(cx: &mut TestAppContext) {
    let settings = TempSettings::new("history-compact", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    let cell = "trend-cell-codex-personal";

    let compact = label(cx, handle, cell).unwrap();
    assert!(
        compact.starts_with("ChatGPT · Codex (personal · Pro) trend. Last 14 days: Latest 91%"),
        "{compact}"
    );
    assert!(compact.contains("Low ") && compact.contains("samples"), "{compact}");

    open_history(cx, handle);
    click(cx, handle, "history-show");

    // Back on the Usage view, the row is there but its trend is gone.
    click(cx, handle, ("view-tab", 0usize));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        label(cx, handle, "provider-badge-codex-personal").is_some(),
        "the table is showing the account"
    );
    assert!(label(cx, handle, cell).is_none(), "a hidden account shows no trend");
}

#[gpui_kit::test]
fn history_follows_the_usage_selection_until_an_account_is_picked(cx: &mut TestAppContext) {
    let settings = TempSettings::new("history-follow", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let (view, _) = cx.update(|cx| dashboard.read(cx).history_parts());
    let shown = |cx: &mut TestAppContext| cx.update(|cx| view.read(cx).shown()).unwrap().0;
    let row_id = |cx: &mut TestAppContext, ix: usize| cx.update(|cx| dashboard.read(cx).account_id(ix)).unwrap();

    // Selecting another Usage row after the first load still carries over.
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.select_row(2, cx)));
    cx.run_until_parked();
    let third = row_id(cx, 2);
    open_history(cx, handle);
    assert_eq!(shown(cx), third);

    // Picking an account in History pins it; later Usage selections don't move it.
    click(cx, handle, ("history-account", 4usize));
    let picked = row_id(cx, 4);
    assert_eq!(shown(cx), picked);
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.select_row(1, cx)));
    cx.run_until_parked();
    assert_eq!(shown(cx), picked);
}

#[gpui_kit::test]
fn single_balance_account_preferences_move_to_its_configured_id(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "legacy-ids",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "or-1", "providerId": "OpenRouter", "displayLabel": "OpenRouter", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    std::fs::write(
        settings.0.join("dashboard.json"),
        r#"{ "version": 1, "hiddenHistory": ["openrouter"] }"#,
    )
    .unwrap();
    cx.update(|cx| {
        SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default()));
        crate::prefs_hub::PrefsHub::init(cx, &settings.0);
    });

    // One configured OpenRouter account owns the legacy history; Moonshot has no records, so its implicit
    // account keeps reporting under the legacy id and nothing moves for it.
    let renames = cx.update(|cx| crate::providers::legacy_ids(SettingsHub::global(cx)));
    assert_eq!(renames, vec![("openrouter", "or-1".to_owned())]);
    let configured = renames[0].1.clone();

    cx.update(|cx| crate::prefs_hub::PrefsHub::rename_accounts(cx, &renames));
    let shows = |cx: &mut TestAppContext, id: &str| cx.update(|cx| crate::prefs_hub::PrefsHub::shows(cx, id));
    assert!(
        !shows(cx, &configured),
        "the hidden preference follows the account to its configured id"
    );
    assert!(shows(cx, "openrouter"));
    assert_eq!(hidden_on_disk(&settings), serde_json::json!([configured]));
}

#[gpui_kit::test]
fn legacy_history_is_not_moved_when_several_accounts_could_own_it(cx: &mut TestAppContext) {
    // Two OpenRouter accounts, only one enabled: the legacy history may belong to either, so it stays put.
    let settings = TempSettings::new(
        "legacy-ambiguous",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "old", "providerId": "OpenRouter", "displayLabel": "Old", "enabled": false,
              "authenticationMethod": "ApiKey" },
            { "id": "new", "providerId": "OpenRouter", "displayLabel": "New", "enabled": true,
              "authenticationMethod": "ApiKey" },
            { "id": "kimi", "providerId": "Moonshot", "displayLabel": "Kimi", "enabled": false,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let renames = cx.update(|cx| crate::providers::legacy_ids(SettingsHub::global(cx)));
    // Moonshot's one account is disabled but still the only owner, so its legacy id moves to it.
    assert_eq!(renames, vec![("moonshot", "kimi".to_owned())]);
}

fn legacy_history_after_migration(cx: &mut TestAppContext, settings_json: &str, name: &str) -> (usize, usize) {
    use codexbar_store::HistoryStore;
    use codexbar_store::summary::Point;
    use std::sync::Mutex;

    let settings = TempSettings::new(name, settings_json);
    cx.update(|cx| {
        SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default()));
        crate::prefs_hub::PrefsHub::init(cx, &settings.0);
    });
    let mut store = HistoryStore::in_memory(chrono::Duration::days(30));
    store.insert_points("openrouter", "credits", &[Point::new(chrono::Utc::now(), 12.5)]);
    let history = Mutex::new(store);
    cx.update(|cx| crate::dashboard::migrate_legacy_ids(&history, cx));
    let store = history.lock().unwrap();
    let legacy = store.series("openrouter", "credits").count();
    (legacy, store.len() - legacy)
}

#[gpui_kit::test]
fn legacy_history_moves_only_when_settings_are_readable(cx: &mut TestAppContext) {
    // Readable settings with one configured OpenRouter account: it owns the legacy history.
    let one = r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "or-1", "providerId": "OpenRouter", "displayLabel": "OpenRouter", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#;
    assert_eq!(legacy_history_after_migration(cx, one, "migrate-readable"), (0, 1));
}

#[gpui_kit::test]
fn legacy_history_stays_put_while_no_account_is_configured(cx: &mut TestAppContext) {
    // The implicit account still reports under the legacy id, so moving its history would orphan it once the first
    // account is configured with a new id.
    assert_eq!(legacy_history_after_migration(cx, "{}", "migrate-implicit"), (1, 0));
}

#[gpui_kit::test]
fn legacy_history_stays_put_when_settings_are_from_a_newer_version(cx: &mut TestAppContext) {
    // A newer schema can't be read, so the hub falls back to defaults; nothing may move on their say-so.
    let newer = r#"{ "accountConfigurationVersion": 3, "accounts": [] }"#;
    assert_eq!(legacy_history_after_migration(cx, newer, "migrate-newer"), (1, 0));
}

const ALERTS_ON: &str = r#"{ "version": 1, "alerts": { "enabled": true, "usageThreshold": 0.8, "balanceThreshold": 10,
    "warning": true, "critical": true } }"#;

/// Opens the demo dashboard with alert settings in `dashboard.json` and a recording notifier.
fn open_with_alerts(cx: &mut TestAppContext, settings: &TempSettings) -> (Entity<Dashboard>, Arc<RecordingNotifier>) {
    let notifier = Arc::new(RecordingNotifier::default());
    let recorder = notifier.clone();
    cx.update(|cx| crate::notifications::Notifications::init(cx, recorder, true));
    let (_, dashboard) = open_dashboard(cx, settings);
    (dashboard, notifier)
}

fn active_on_disk(settings: &TempSettings) -> Vec<String> {
    let text = std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    json["activeAlerts"]
        .as_array()
        .map(|keys| keys.iter().filter_map(|key| key.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

fn refresh(cx: &mut TestAppContext, dashboard: &Entity<Dashboard>) {
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    cx.run_until_parked();
}

#[gpui_kit::test]
fn alerts_notify_once_per_condition_and_survive_a_restart(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let (dashboard, notifier) = open_with_alerts(cx, &settings);

    let shown: Vec<String> = notifier
        .shown
        .lock()
        .unwrap()
        .iter()
        .map(|alert| alert.title.clone())
        .collect();
    // The demo's Codex 5-hour window is at 91% and about to run out; Moonshot has $7.85 left, under $10.
    let has = |title: &str| shown.iter().any(|shown| shown == title);
    assert!(
        has("ChatGPT · Codex (personal · Pro): 5-hour window at 91%"),
        "{shown:?}"
    );
    assert!(
        has("ChatGPT · Codex (personal · Pro): 5-hour window limit soon"),
        "{shown:?}"
    );
    assert!(
        !has("ChatGPT · Codex (personal · Pro): 5-hour window at risk"),
        "covered by limit soon"
    );
    assert!(has("Moonshot (Kimi): $7.85 left"), "{shown:?}");
    let active = active_on_disk(&settings);
    assert!(
        active.len() > shown.len(),
        "delivered alerts and the conditions they cover are remembered"
    );

    // Another refresh with the same conditions notifies nothing new.
    refresh(cx, &dashboard);
    assert_eq!(notifier.shown.lock().unwrap().len(), shown.len());

    // A restart reads the remembered alerts and stays quiet too.
    cx.update(|cx| crate::prefs_hub::PrefsHub::init(cx, &settings.0));
    refresh(cx, &dashboard);
    assert_eq!(notifier.shown.lock().unwrap().len(), shown.len());
}

#[gpui_kit::test]
fn alerts_are_off_until_enabled(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-off", "{}");
    let (dashboard, notifier) = open_with_alerts(cx, &settings);
    assert!(notifier.shown.lock().unwrap().is_empty());

    cx.update(|cx| crate::prefs_hub::PrefsHub::update_alert_settings(cx, |alerts| alerts.enabled = true));
    refresh(cx, &dashboard);
    assert!(!notifier.shown.lock().unwrap().is_empty());
}

#[gpui_kit::test]
fn blocked_notifications_are_retried_once_allowed(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-blocked", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let notifier = Arc::new(RecordingNotifier::default());
    *notifier.blocked.lock().unwrap() = Some("Notifications are off for CodexBar.".into());
    let recorder = notifier.clone();
    cx.update(|cx| crate::notifications::Notifications::init(cx, recorder, true));
    let (_, dashboard) = open_dashboard(cx, &settings);

    assert!(notifier.shown.lock().unwrap().is_empty());
    assert!(active_on_disk(&settings).is_empty(), "nothing is marked as delivered");
    let problem = cx.update(|cx| crate::notifications::Notifications::problem(cx));
    assert_eq!(problem.as_deref(), Some("Notifications are off for CodexBar."));

    *notifier.blocked.lock().unwrap() = None;
    refresh(cx, &dashboard);
    assert!(
        !notifier.shown.lock().unwrap().is_empty(),
        "allowed again, the alerts arrive"
    );
    assert_eq!(cx.update(|cx| crate::notifications::Notifications::problem(cx)), None);
}

#[gpui_kit::test]
fn reset_lets_active_conditions_notify_again(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-reset", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let (dashboard, notifier) = open_with_alerts(cx, &settings);
    let first = notifier.shown.lock().unwrap().len();
    assert!(first > 0);

    cx.update(crate::notifications::Notifications::reset);
    assert!(active_on_disk(&settings).is_empty());
    refresh(cx, &dashboard);
    assert_eq!(notifier.shown.lock().unwrap().len(), first * 2);
}

#[gpui_kit::test]
fn alerts_settings_page_shows_status_and_actions(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-page", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let (dashboard, _) = open_with_alerts(cx, &settings);
    let handle = cx.windows()[0];
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(DashboardView::Settings, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    // The Alerts page is the third item in the settings sidebar.
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-2", cx)
    })
    .unwrap();
    cx.run_until_parked();
    let status = label(cx, handle, "alerts-status").unwrap();
    assert!(
        status.starts_with(if cfg!(windows) {
            "Windows notifications are on."
        } else {
            "Notifications are on."
        }) && status.contains("active"),
        "{status}"
    );

    click(cx, handle, "alerts-reset");
    let status = label(cx, handle, "alerts-status").unwrap();
    assert_eq!(
        status,
        if cfg!(windows) {
            "Windows notifications are on. No alerts are active."
        } else {
            "Notifications are on. No alerts are active."
        }
    );
}

#[gpui_kit::test]
fn demo_alerts_never_touch_dashboard_json(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-demo", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let notifier = Arc::new(RecordingNotifier::default());
    let recorder = notifier.clone();
    cx.update(|cx| crate::notifications::Notifications::init(cx, recorder, false));
    let (dashboard, _) = {
        let (handle, dashboard) = open_dashboard(cx, &settings);
        (dashboard, handle)
    };
    assert!(
        !notifier.shown.lock().unwrap().is_empty(),
        "the demo still evaluates and records alerts"
    );
    assert!(
        active_on_disk(&settings).is_empty(),
        "but its synthetic keys stay in memory"
    );
    // And remembers them in memory, so a second demo refresh doesn't repeat them.
    let shown = notifier.shown.lock().unwrap().len();
    refresh(cx, &dashboard);
    assert_eq!(notifier.shown.lock().unwrap().len(), shown);
}

#[gpui_kit::test]
fn a_notification_windows_failed_to_raise_is_sent_again(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-failed", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let (dashboard, notifier) = open_with_alerts(cx, &settings);
    let first = notifier.shown.lock().unwrap().len();
    let lost = notifier.shown.lock().unwrap()[0].clone();

    // Windows accepted the first toast but later raised `Failed` for it; the clock resends it without a refresh.
    notifier.failed.lock().unwrap().extend(lost.keys().cloned());
    cx.executor().advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    let shown = notifier.shown.lock().unwrap();
    assert_eq!(shown.len(), first + 1, "only the failed one is sent again");
    assert_eq!(shown.last().unwrap().title, lost.title);
    let _ = dashboard;
}

#[gpui_kit::test]
fn changing_a_threshold_judges_held_alerts_afresh(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-threshold", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let (_, _) = open_with_alerts(cx, &settings);
    let has_usage = |keys: &[String]| keys.iter().any(|key| key.ends_with("|usage"));
    assert!(has_usage(&active_on_disk(&settings)));

    cx.update(|cx| crate::prefs_hub::PrefsHub::update_alert_settings(cx, |alerts| alerts.usage_threshold = 0.95));
    let active = active_on_disk(&settings);
    assert!(!has_usage(&active), "usage alerts are re-judged against 95%");
    assert!(
        active.iter().any(|key| key.ends_with("|balance")),
        "other kinds keep theirs"
    );
}

#[gpui_kit::test]
fn alerts_of_an_account_that_disappears_stay_until_reset(cx: &mut TestAppContext) {
    use codexbar_core::alerts::{AlertKind, alert_key};
    let key = alert_key("removed-account", "weekly", AlertKind::Usage);
    let kept = cx.update(|cx| {
        crate::notifications::Notifications::init(cx, Arc::new(RecordingNotifier::default()), false);
        crate::notifications::Notifications::seed_for_test(cx, [key.clone()].into());
        // A refresh without that account (removed, disabled or its provider failed) leaves its key alone.
        crate::notifications::process(cx, &[], chrono::Utc::now());
        crate::notifications::Notifications::active(cx)
    });
    assert!(kept.contains(&key));
    cx.update(crate::notifications::Notifications::reset);
    assert!(
        cx.update(|cx| crate::notifications::Notifications::active(cx))
            .is_empty()
    );
}

#[gpui_kit::test]
fn a_test_notification_windows_failed_to_raise_shows_why(cx: &mut TestAppContext) {
    let notifier = Arc::new(RecordingNotifier::default());
    let recorder = notifier.clone();
    let problem = cx.update(|cx| {
        crate::notifications::Notifications::init(cx, recorder, false);
        crate::notifications::Notifications::send_test(cx);
        // Windows accepted the sample, then raised `Failed` for it (it has no alert key).
        notifier.failed.lock().unwrap().push(String::new());
        *notifier.reason.lock().unwrap() = Some("Windows couldn't show a notification: access denied".into());
        crate::notifications::retry_failed(cx, &[], chrono::Utc::now());
        crate::notifications::Notifications::problem(cx)
    });
    assert_eq!(
        problem.as_deref(),
        Some("Windows couldn't show a notification: access denied")
    );
    assert!(
        cx.update(|cx| crate::notifications::Notifications::active(cx))
            .is_empty(),
        "no empty key is kept"
    );
}

#[gpui_kit::test]
fn a_successful_resend_clears_the_failure_message(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-resend-clears", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let (_, notifier) = open_with_alerts(cx, &settings);
    let lost = notifier.shown.lock().unwrap()[0].clone();

    notifier.failed.lock().unwrap().extend(lost.keys().cloned());
    *notifier.reason.lock().unwrap() = Some("Windows couldn't show a notification: busy".into());
    cx.executor().advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        cx.update(|cx| crate::notifications::Notifications::problem(cx)),
        None,
        "the resend went through"
    );
}

#[gpui_kit::test]
fn a_blocked_message_clears_once_notifications_are_on_again(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-unblock", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let notifier = Arc::new(RecordingNotifier::default());
    *notifier.blocked.lock().unwrap() = Some("Notifications are off for CodexBar.".into());
    let recorder = notifier.clone();
    cx.update(|cx| crate::notifications::Notifications::init(cx, recorder, true));
    let (_, dashboard) = open_dashboard(cx, &settings);
    assert!(
        cx.update(|cx| crate::notifications::Notifications::problem(cx))
            .is_some()
    );

    // The user turns alerts off, then notifications back on: nothing to send, but the message is out of date.
    cx.update(|cx| crate::prefs_hub::PrefsHub::update_alert_settings(cx, |alerts| alerts.enabled = false));
    *notifier.blocked.lock().unwrap() = None;
    refresh(cx, &dashboard);
    assert_eq!(cx.update(|cx| crate::notifications::Notifications::problem(cx)), None);
}

#[gpui_kit::test]
fn demo_preferences_stay_in_memory(cx: &mut TestAppContext) {
    let dir = TempSettings::new("prefs-demo", "{}");
    cx.update(|cx| {
        crate::prefs_hub::PrefsHub::init_in_memory(cx);
        crate::prefs_hub::PrefsHub::update_alert_settings(cx, |alerts| alerts.enabled = true);
    });
    assert!(
        cx.update(|cx| crate::prefs_hub::PrefsHub::alert_settings(cx)).enabled,
        "applies in memory"
    );
    assert!(!dir.0.join("dashboard.json").exists(), "nothing is written");
}

#[gpui_kit::test]
fn alerts_pause_while_preferences_cannot_be_saved(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alerts-readonly", "{}");
    std::fs::write(
        settings.0.join("dashboard.json"),
        r#"{ "version": 2, "alerts": { "enabled": true, "usageThreshold": 0.8, "balanceThreshold": 10 } }"#,
    )
    .unwrap();
    let (_, notifier) = open_with_alerts(cx, &settings);
    assert!(
        notifier.shown.lock().unwrap().is_empty(),
        "nothing is sent that couldn't be remembered"
    );
    let problem = cx
        .update(|cx| crate::notifications::Notifications::problem(cx))
        .unwrap();
    assert!(problem.starts_with("Alerts are paused"), "{problem}");
}

// --- Refresh lifecycle (#76): a live dashboard over fake providers.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use codexbar_core::{AccountId, AccountSnapshot, Metric, Provider};
use codexbar_providers::{ProviderError, UsageProvider};

use crate::account_table::AccountState;

/// A provider whose next result the test controls: `Some(used)` returns one account, `None` fails.
struct FakeProvider {
    name: &'static str,
    /// The configured account this adapter serves, like a second OpenRouter account.
    account: Option<&'static str>,
    /// The settings record it was built for, when it reports under another id (a Codex adapter's identity).
    record: Option<&'static str>,
    kind: Provider,
    id: &'static str,
    next: Mutex<Option<f64>>,
    calls: AtomicUsize,
    /// How a fetch with no usage fails; a network error unless `failing_with` says otherwise.
    error: Mutex<ProviderError>,
    /// A credential the adapter holds; it must never reach snapshots.json.
    _key: &'static str,
}

impl FakeProvider {
    fn new(kind: Provider, id: &'static str, used: Option<f64>) -> Arc<Self> {
        Arc::new(Self {
            name: kind.display_name(),
            account: None,
            record: None,
            kind,
            id,
            next: Mutex::new(used),
            calls: AtomicUsize::new(0),
            error: Mutex::new(ProviderError::Network),
            _key: "sk-test-secret-key",
        })
    }

    /// Fails every fetch with `error` until `set` gives it usage.
    fn failing_with(self: Arc<Self>, error: ProviderError) -> Arc<Self> {
        *self.error.lock().unwrap() = error;
        self.set(None);
        self
    }

    /// An adapter for one configured account, reporting under that account's id.
    fn for_account(kind: Provider, id: &'static str, used: Option<f64>) -> Arc<Self> {
        let mut provider = Arc::try_unwrap(Self::new(kind, id, used)).ok().unwrap();
        provider.account = Some(id);
        Arc::new(provider)
    }

    /// An adapter built for settings record `record`, reporting under the identity `id`, as Codex's do.
    fn for_record(kind: Provider, id: &'static str, record: &'static str) -> Arc<Self> {
        let mut provider = Arc::try_unwrap(Self::for_account(kind, id, None)).ok().unwrap();
        provider.record = Some(record);
        Arc::new(provider)
    }

    fn set(&self, used: Option<f64>) {
        *self.next.lock().unwrap() = used;
    }

    /// Makes the next fetch succeed with an account that has no metrics (unlimited quotas).
    fn set_empty(&self) {
        *self.next.lock().unwrap() = Some(f64::NAN);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl UsageProvider for FakeProvider {
    fn name(&self) -> &'static str {
        self.name
    }

    fn account_id(&self) -> Option<&str> {
        self.account
    }

    fn account_label(&self) -> Option<&str> {
        self.account.map(|id| if id == "or-1" { "Personal" } else { "Team" })
    }

    fn settings_record(&self) -> Option<&str> {
        self.record
    }

    fn fetch(&self, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match *self.next.lock().unwrap() {
            Some(used) if used.is_nan() => Ok(vec![AccountSnapshot::new(
                AccountId::new(self.id),
                self.kind,
                Vec::new(),
                now,
            )]),
            Some(used) => Ok(vec![AccountSnapshot::new(
                AccountId::new(self.id),
                self.kind,
                vec![Metric::Window {
                    label: "Weekly".into(),
                    used,
                    resets_at: fake_resets_at(),
                    pace: None,
                    length: None,
                }],
                now,
            )]),
            None => Err(self.error.lock().unwrap().clone()),
        }
    }
}

/// The reset time the fake providers report: three days ahead, fixed for the whole test run. Computing it per fetch
/// gave every fetch a different reset, so history recorded the same usage twice whenever two fetches fell in
/// different seconds, which made history-count tests fail at random on slower machines.
fn fake_resets_at() -> chrono::DateTime<chrono::Utc> {
    static RESETS_AT: std::sync::OnceLock<chrono::DateTime<chrono::Utc>> = std::sync::OnceLock::new();
    *RESETS_AT.get_or_init(|| chrono::Utc::now() + chrono::Duration::days(3))
}

/// Opens a live dashboard over `providers` without letting its first fetch run yet.
fn open_live(cx: &mut TestAppContext, settings: &TempSettings, providers: Vec<Arc<FakeProvider>>) -> Entity<Dashboard> {
    open_live_with(cx, settings, providers, MemoryCredentialStore::default())
}

/// `open_live` with a chosen credential store, such as one that always fails.
fn open_live_with(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    providers: Vec<Arc<FakeProvider>>,
    store: impl CredentialStore + 'static,
) -> Entity<Dashboard> {
    let providers = providers
        .into_iter()
        .map(|provider| provider as Arc<dyn UsageProvider>)
        .collect();
    open_live_dyn(cx, settings, providers, store)
}

/// `open_live` with any providers, such as one returning a real parser's output.
fn open_live_fixed(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    providers: Vec<Arc<dyn UsageProvider>>,
) -> Entity<Dashboard> {
    open_live_dyn(cx, settings, providers, MemoryCredentialStore::default())
}

fn open_live_dyn(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    providers: Vec<Arc<dyn UsageProvider>>,
    store: impl CredentialStore + 'static,
) -> Entity<Dashboard> {
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |_| providers.clone());
    open_live_factory(cx, settings, factory, store)
}

/// `open_live` with any provider factory, such as one that follows the account settings.
fn open_live_factory(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    factory: crate::dashboard::ProviderFactory,
    store: impl CredentialStore + 'static,
) -> Entity<Dashboard> {
    use codexbar_store::HistoryStore;
    let history = HistoryStore::in_memory(chrono::Duration::days(30));
    open_live_history(cx, settings, factory, store, history)
}

/// `open_live_factory` over a chosen usage history, read as the dashboard opens.
fn open_live_history(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    factory: crate::dashboard::ProviderFactory,
    store: impl CredentialStore + 'static,
    history: codexbar_store::HistoryStore,
) -> Entity<Dashboard> {
    let history = Arc::new(Mutex::new(history));
    cx.update(|cx| {
        gpui_kit::init(cx);
        // Dialogs slide in over real time; a slow machine would click a button mid-slide and miss it.
        cx.set_reduce_motion(true);
        theme::init(cx);
        SettingsHub::init_with(cx, &settings.0, Arc::new(store));
        crate::prefs_hub::PrefsHub::init(cx, &settings.0);
        zoom::init(cx);
        crate::notifications::Notifications::init(cx, Arc::new(RecordingNotifier::default()), false);
        // Never the real Codex CLI or browser; tests that sign in install their own fake.
        if cx.try_global::<crate::codex_sign_in::Service>().is_none() {
            crate::codex_sign_in::init_with(cx, Arc::new(codex_fixture::FakeCodexSignIn::default()));
        }
        if cx.try_global::<crate::cursor_sign_in::Service>().is_none() {
            crate::cursor_sign_in::init_with(cx, Arc::new(cursor_fixture::FakeCursor::default()));
        }
        if cx.try_global::<crate::claude_sign_in::Service>().is_none() {
            crate::claude_sign_in::init_with(cx, Arc::new(claude_fixture::FakeClaude::default()));
        }
        if cx.try_global::<crate::github_sign_in::Service>().is_none() {
            crate::github_sign_in::init_with(cx, Arc::new(github_fixture::FakeGitHub::default()));
        }
        if cx.try_global::<crate::opencode_sign_in::Service>().is_none() {
            crate::opencode_sign_in::init_with(cx, Arc::new(opencode_fixture::FakeOpenCode::default()));
        }
        if cx.try_global::<crate::gemini_sign_in::Service>().is_none() {
            crate::gemini_sign_in::init_with(cx, Arc::new(gemini_fixture::FakeGemini::default()));
        }
        if cx.try_global::<crate::grok_sign_in::Service>().is_none() {
            crate::grok_sign_in::init_with(cx, Arc::new(grok_fixture::FakeGrok::default()));
        }
        // Never a real CLI's sign-in window (#337).
        if cx.try_global::<crate::sign_in_help::Service>().is_none() {
            crate::sign_in_help::init_with(cx, Arc::new(FakeCliSignIn::default()));
        }
    });
    let mut dashboard = None;
    cx.open_window(size(px(1440.), px(960.)), |window, cx| {
        let source = DataSource::Live {
            history,
            providers: factory,
        };
        let view = cx.new(|cx| Dashboard::new(source, window, cx));
        dashboard = Some(view.clone());
        Root::new(view, window, cx)
    });
    dashboard.unwrap()
}

fn ids(cx: &mut TestAppContext, dashboard: &Entity<Dashboard>) -> Vec<String> {
    cx.update(|cx| dashboard.read(cx).account_ids())
}

fn state(cx: &mut TestAppContext, dashboard: &Entity<Dashboard>, id: &str) -> AccountState {
    cx.update(|cx| dashboard.read(cx).state(id))
}

#[gpui_kit::test]
fn restored_snapshots_show_before_the_first_fetch(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-restore", "{}");
    let saved = AccountSnapshot::new(
        AccountId::new("claude-1"),
        Provider::Claude,
        Vec::new(),
        chrono::Utc::now(),
    );
    codexbar_store::snapshots::save_snapshots(&settings.0, &[saved]).unwrap();
    let claude = FakeProvider::new(Provider::Claude, "claude-1", Some(0.4));
    let dashboard = open_live(cx, &settings, vec![claude.clone()]);

    assert_eq!(
        ids(cx, &dashboard),
        vec!["claude-1"],
        "the saved account is shown at once"
    );
    assert_eq!(state(cx, &dashboard, "claude-1"), AccountState::Restored);
    cx.run_until_parked();
    assert_eq!(claude.calls(), 1);
    assert_eq!(state(cx, &dashboard, "claude-1"), AccountState::Fresh);
}

// SFL round 3 on #344: a Copilot user switched off while CodexBar was closed doesn't show their saved usage at start,
// though another Copilot user keeps Copilot's one adapter.
#[gpui_kit::test]
fn a_switched_off_copilot_user_s_saved_usage_isn_t_restored(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "lifecycle-restore-copilot-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": false,
              "authenticationMethod": "CommandLine", "externalAccountId": "bob" } ] }"#,
    );
    let saved = ["copilot-alice", "copilot-bob"]
        .map(|id| AccountSnapshot::new(AccountId::new(id), Provider::Copilot, Vec::new(), chrono::Utc::now()));
    codexbar_store::snapshots::save_snapshots(&settings.0, &saved).unwrap();
    let copilot = FakeProvider::new(Provider::Copilot, "copilot-alice", Some(0.4));
    let dashboard = open_live(cx, &settings, vec![copilot]);
    assert_eq!(
        ids(cx, &dashboard),
        vec!["copilot-alice"],
        "Alice's only, before the first fetch"
    );
}

#[gpui_kit::test]
fn configured_providers_show_a_placeholder_until_their_first_result(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-placeholder", "{}");
    let cursor = FakeProvider::new(Provider::Cursor, "cursor-1", Some(0.2));
    let dashboard = open_live(cx, &settings, vec![cursor]);

    assert_eq!(ids(cx, &dashboard), vec!["pending:cursor"]);
    assert_eq!(state(cx, &dashboard, "pending:cursor"), AccountState::Loading);
    cx.run_until_parked();
    assert_eq!(
        ids(cx, &dashboard),
        vec!["cursor-1"],
        "the placeholder is replaced by the real account"
    );
}

#[gpui_kit::test]
fn overlapping_refreshes_run_one_at_a_time_with_one_follow_up(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-coalesce", "{}");
    let codex = FakeProvider::new(Provider::Codex, "codex-1", Some(0.3));
    let dashboard = open_live(cx, &settings, vec![codex.clone()]);

    // The startup fetch is running; three more requests coalesce into a single follow-up batch.
    for _ in 0..3 {
        cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    }
    cx.run_until_parked();
    assert_eq!(codex.calls(), 2, "the startup batch plus one queued follow-up");
}

#[gpui_kit::test]
fn a_failed_refresh_keeps_last_good_usage_marked_stale(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-failure", "{}");
    let claude = FakeProvider::new(Provider::Claude, "claude-1", Some(0.6));
    let dashboard = open_live(cx, &settings, vec![claude.clone()]);
    cx.run_until_parked();

    claude.set(None);
    refresh(cx, &dashboard);
    assert_eq!(ids(cx, &dashboard), vec!["claude-1"], "still shown");
    match state(cx, &dashboard, "claude-1") {
        AccountState::Failed(error) => assert!(!error.is_empty()),
        other => panic!("expected a stale account, got {other:?}"),
    }
    assert_eq!(cx.update(|cx| dashboard.read(cx).failed_providers()), vec!["Claude"]);
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let tag = label(cx, handle, "state-claude-1").unwrap();
    assert!(tag.starts_with("Stale. Refresh failed:"), "{tag}");
}

#[gpui_kit::test]
fn retry_fetches_only_the_failed_provider(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-retry", "{}");
    let claude = FakeProvider::new(Provider::Claude, "claude-1", None);
    let cursor = FakeProvider::new(Provider::Cursor, "cursor-1", Some(0.2));
    let dashboard = open_live(cx, &settings, vec![claude.clone(), cursor.clone()]);
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| dashboard.read(cx).failed_providers()), vec!["Claude"]);

    claude.set(Some(0.5));
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "retry-Claude");
    assert_eq!((claude.calls(), cursor.calls()), (2, 1), "only Claude is fetched again");
    assert!(cx.update(|cx| dashboard.read(cx).failed_providers()).is_empty());
    let mut shown = ids(cx, &dashboard);
    shown.sort();
    assert_eq!(
        shown,
        vec!["claude-1", "cursor-1"],
        "the other provider's account stays"
    );
    assert_eq!(state(cx, &dashboard, "claude-1"), AccountState::Fresh);
}

// Open settings on a failure row (#188): a sign-in or key failure lands on the failed account in Settings.

#[gpui_kit::test]
fn a_failed_key_opens_settings_on_that_accounts_dialog(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-open-settings-key",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "or-2", "providerId": "OpenRouter", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let expired = FakeProvider::for_account(Provider::OpenRouter, "or-2", None).failing_with(ProviderError::Expired {
        hint: "Enter a new key.",
    });
    let dashboard = open_live(cx, &settings, vec![expired]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "retry-OpenRouter-or-2"), "Retry stays");
    assert_eq!(
        label(cx, handle, "fix-OpenRouter-or-2").as_deref(),
        Some("Open settings for OpenRouter · Team")
    );

    click(cx, handle, "fix-OpenRouter-or-2");
    assert_eq!(cx.update(|cx| dashboard.read(cx).view()), DashboardView::Settings);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        label(cx, handle, "account-detail-or-2").is_some(),
        "Settings opens on the Accounts page"
    );
    assert!(visible(cx, handle, "account-save"), "the account's dialog is open");
}

#[gpui_kit::test]
fn a_provider_codexbar_signs_in_opens_settings_on_its_row_without_a_dialog(cx: &mut TestAppContext) {
    let settings = TempSettings::new("failure-open-settings-managed", "{}");
    let signed_out = FakeProvider::new(Provider::Codex, "codex-1", None).failing_with(ProviderError::NotSignedIn {
        hint: "Run codex login.",
    });
    let dashboard = open_live(cx, &settings, vec![signed_out]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    click(cx, handle, "fix-ChatGPT · Codex");
    assert_eq!(cx.update(|cx| dashboard.read(cx).view()), DashboardView::Settings);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        visible(cx, handle, "add-Codex"),
        "the Accounts page shows the Codex group"
    );
    assert!(
        !visible(cx, handle, "account-save"),
        "no dialog: the row's own sign-in is the fix"
    );
}

#[gpui_kit::test]
fn a_failure_reported_under_the_identity_a_record_holds_targets_that_record(cx: &mut TestAppContext) {
    // Two Codex accounts CodexBar signed in report under their ChatGPT identities, not their record ids.
    let settings = TempSettings::new(
        "failure-open-settings-owned",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-1", "providerId": "Codex", "displayLabel": "Personal", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "user_a" },
            { "id": "cx-2", "providerId": "Codex", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "user_b" } ] }"#,
    );
    let personal = FakeProvider::for_account(Provider::Codex, "user_a", Some(0.2));
    let team = FakeProvider::for_account(Provider::Codex, "user_b", None)
        .failing_with(ProviderError::Expired { hint: "Sign in again." });
    let dashboard = open_live(cx, &settings, vec![personal, team]);
    cx.run_until_parked();
    let target = cx.update(|cx| {
        dashboard
            .read(cx)
            .settings_target_record("ChatGPT · Codex", Some("user_b".to_owned()), cx)
    });
    assert_eq!(
        target.as_deref(),
        Some("cx-2"),
        "the failed account's own record, not the first"
    );
}

// Sign-in help on a failure row (#337): the sign-in itself, not just a way to Settings.

/// A CLI's sign-in that never opens a window: it answers with `result` and records which CLI was asked.
#[derive(Default)]
struct FakeCliSignIn {
    result: Mutex<Option<codexbar_providers::cli_sign_in::CliSignInError>>,
    runs: Mutex<Vec<codexbar_providers::cli_sign_in::Cli>>,
}

impl FakeCliSignIn {
    fn failing(error: codexbar_providers::cli_sign_in::CliSignInError) -> Arc<Self> {
        let fake = Self::default();
        *fake.result.lock().unwrap() = Some(error);
        Arc::new(fake)
    }
}

impl crate::sign_in_help::CliSignIn for FakeCliSignIn {
    fn sign_in(
        &self,
        cli: codexbar_providers::cli_sign_in::Cli,
    ) -> Result<(), codexbar_providers::cli_sign_in::CliSignInError> {
        self.runs.lock().unwrap().push(cli);
        match self.result.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[gpui_kit::test]
fn the_console_cli_sign_in_is_the_default_until_a_test_sets_another(cx: &mut TestAppContext) {
    cx.update(|cx| {
        assert!(cx.try_global::<crate::sign_in_help::Service>().is_none());
        // Without a service set, the console one; never asked to sign in here.
        let _console = crate::sign_in_help::service(cx);
        crate::sign_in_help::init(cx);
        assert!(cx.try_global::<crate::sign_in_help::Service>().is_some());
    });
}

/// A Copilot account on the GitHub CLI's own sign-in (Command line), signed out.
fn signed_out_copilot(
    cx: &mut TestAppContext,
    name: &str,
    cli: Arc<FakeCliSignIn>,
) -> (Arc<FakeProvider>, AnyWindowHandle, TempSettings) {
    let settings = TempSettings::new(
        name,
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "octocat" } ] }"#,
    );
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli));
    let copilot = FakeProvider::for_account(Provider::Copilot, "cp-1", None).failing_with(ProviderError::NotSignedIn {
        hint: "Sign in to the GitHub CLI for this account.",
    });
    let _dashboard = open_live(cx, &settings, vec![copilot.clone()]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (copilot, handle, settings)
}

#[gpui_kit::test]
fn a_github_cli_account_signs_in_from_its_failure_row_and_fetches_again(cx: &mut TestAppContext) {
    let cli = Arc::new(FakeCliSignIn::default());
    let (copilot, handle, _settings) = signed_out_copilot(cx, "failure-cli-sign-in", cli.clone());
    assert_eq!(
        label(cx, handle, "cli-sign-in-Copilot-cp-1").as_deref(),
        Some("Sign in to Copilot · Team with the GitHub CLI")
    );
    assert!(
        visible(cx, handle, "cli-docs-Copilot-cp-1"),
        "the GitHub CLI's own instructions"
    );
    assert!(
        visible(cx, handle, "switch-sign-in-Copilot-cp-1"),
        "CodexBar's sign-in instead"
    );
    assert!(visible(cx, handle, "fix-Copilot-cp-1") && visible(cx, handle, "retry-Copilot-cp-1"));
    assert!(cli.runs.lock().unwrap().is_empty(), "nothing starts without a click");

    // The user signs the GitHub CLI in; the account is fetched again and its row goes.
    copilot.set(Some(0.3));
    let calls = copilot.calls.load(std::sync::atomic::Ordering::SeqCst);
    click(cx, handle, "cli-sign-in-Copilot-cp-1");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![codexbar_providers::cli_sign_in::Cli::GitHub]
    );
    assert!(
        copilot.calls.load(std::sync::atomic::Ordering::SeqCst) > calls,
        "fetched again"
    );
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        !visible(cx, handle, "cli-sign-in-Copilot-cp-1"),
        "the failure row is gone"
    );
}

#[gpui_kit::test]
fn a_missing_github_cli_says_so_and_links_to_it(cx: &mut TestAppContext) {
    let cli = FakeCliSignIn::failing(codexbar_providers::cli_sign_in::CliSignInError::NotInstalled);
    let (_copilot, handle, _settings) = signed_out_copilot(cx, "failure-cli-missing", cli);
    click(cx, handle, "cli-sign-in-Copilot-cp-1");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(
        label(cx, handle, "cli-note-Copilot-cp-1").as_deref(),
        Some("The GitHub CLI isn't installed.")
    );
    assert!(visible(cx, handle, "cli-install-Copilot-cp-1"));
    assert!(
        visible(cx, handle, "cli-sign-in-Copilot-cp-1"),
        "the row stays, to try again"
    );
}

#[gpui_kit::test]
fn an_unfinished_cli_sign_in_says_what_to_run(cx: &mut TestAppContext) {
    let cli = FakeCliSignIn::failing(codexbar_providers::cli_sign_in::CliSignInError::Failed);
    let (_copilot, handle, _settings) = signed_out_copilot(cx, "failure-cli-cancelled", cli);
    click(cx, handle, "cli-sign-in-Copilot-cp-1");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(
        label(cx, handle, "cli-note-Copilot-cp-1").as_deref(),
        Some(
            "The GitHub CLI didn't finish signing in. Try again, or run `gh auth login --web --hostname github.com` \
             in a terminal."
        )
    );
    assert!(!visible(cx, handle, "cli-install-Copilot-cp-1"), "it is installed");
}

#[gpui_kit::test]
fn an_account_codexbar_signs_in_starts_that_sign_in_from_its_row(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-managed-sign-in",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-1", "providerId": "Codex", "displayLabel": "Personal", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let codex = FakeProvider::for_account(Provider::Codex, "cx-1", None)
        .failing_with(ProviderError::NotSignedIn { hint: "Sign in again." });
    let _dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "sign-in-ChatGPT · Codex-cx-1"));
    assert!(
        !visible(cx, handle, "cli-sign-in-ChatGPT · Codex-cx-1"),
        "no CLI for CodexBar's own sign-in"
    );
    assert!(!visible(cx, handle, "switch-sign-in-ChatGPT · Codex-cx-1"));
    click(cx, handle, "sign-in-ChatGPT · Codex-cx-1");
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        exists(cx, handle, "sign-in-status"),
        "the Codex sign-in started, without Settings"
    );
}

// SFL on #340: a CodexBar sign-in that stops before its dialog (its folder can't be made) said why only in Settings.
#[gpui_kit::test]
fn a_codexbar_sign_in_that_cannot_start_says_why_on_its_row(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-managed-cannot-start",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-1", "providerId": "Codex", "displayLabel": "Personal", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    // A file where the account's Codex folder would go.
    std::fs::write(settings.0.join("codex"), "not a folder").unwrap();
    let codex = FakeProvider::for_account(Provider::Codex, "cx-1", None)
        .failing_with(ProviderError::NotSignedIn { hint: "Sign in again." });
    let _dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "sign-in-ChatGPT · Codex-cx-1");
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(!exists(cx, handle, "sign-in-status"), "no sign-in dialog opened");
    let note = label(cx, handle, "cli-note-ChatGPT · Codex-cx-1").unwrap_or_default();
    assert!(
        note.starts_with("Couldn't create the account's Codex folder"),
        "the row says why: {note}"
    );
    // SFL on #340: the same failure again set the same notice, which read as no failure and cleared the note.
    click(cx, handle, "sign-in-ChatGPT · Codex-cx-1");
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(
        label(cx, handle, "cli-note-ChatGPT · Codex-cx-1").as_deref(),
        Some(note.as_str()),
        "a second attempt that fails the same way still says why"
    );
}

/// A signed-out Codex account CodexBar signs in, its row's sign-in started with `fake` standing in for the Codex CLI.
fn managed_codex_sign_in_open(
    cx: &mut TestAppContext,
    name: &str,
    fake: FakeCodexSignIn,
) -> (Entity<Dashboard>, AnyWindowHandle, TempSettings) {
    let settings = TempSettings::new(name, MANAGED_CODEX);
    cx.update(|cx| crate::codex_sign_in::init_with(cx, Arc::new(fake)));
    let codex = FakeProvider::for_account(Provider::Codex, "cx-1", None)
        .failing_with(ProviderError::NotSignedIn { hint: "Sign in again." });
    let dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "sign-in-ChatGPT · Codex-cx-1");
    cx.run_until_parked();
    (dashboard, handle, settings)
}

/// One tick of the dashboard's clock, then a frame.
fn tick(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

// SFL on #340 (#337's criteria): cancelling CodexBar's own sign-in left the row as it was, saying nothing.
#[gpui_kit::test]
fn a_cancelled_codexbar_sign_in_says_so_on_its_row(cx: &mut TestAppContext) {
    let (dashboard, handle, _settings) =
        managed_codex_sign_in_open(cx, "failure-managed-cancel", FakeCodexSignIn::default());
    assert!(exists(cx, handle, "sign-in-status"), "the dialog waits for the browser");
    tick(cx, handle);
    assert!(
        !exists(cx, handle, "cli-note-ChatGPT · Codex-cx-1"),
        "nothing to say while the dialog is open"
    );
    // SFL on #342: a refresh someone else asks for meanwhile (another row's CLI sign-in finishing, another account signed
    // out in Settings) isn't this sign-in succeeding.
    let _ = &dashboard;
    cx.update(SettingsHub::request_refresh);
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        gpui_kit::component::WindowExt::close_dialog(window, cx);
    })
    .unwrap();
    tick(cx, handle);
    assert_eq!(
        label(cx, handle, "cli-note-ChatGPT · Codex-cx-1").as_deref(),
        Some(crate::dashboard::SIGN_IN_CLOSED)
    );
    assert!(
        visible(cx, handle, "sign-in-ChatGPT · Codex-cx-1"),
        "the row stays, to try again"
    );
    tick(cx, handle);
    assert_eq!(
        label(cx, handle, "cli-note-ChatGPT · Codex-cx-1").as_deref(),
        Some(crate::dashboard::SIGN_IN_CLOSED),
        "and keeps saying so"
    );
}

#[gpui_kit::test]
fn a_codexbar_sign_in_that_signs_in_leaves_no_note(cx: &mut TestAppContext) {
    let fake = FakeCodexSignIn::new(Outcome::SignsIn("user-1", "one@example.com"));
    let (_dashboard, handle, _settings) = managed_codex_sign_in_open(cx, "failure-managed-signs-in", fake);
    tick(cx, handle);
    assert!(!exists(cx, handle, "sign-in-status"), "the dialog closed on success");
    assert!(
        !exists(cx, handle, "cli-note-ChatGPT · Codex-cx-1"),
        "a sign-in that worked isn't called closed"
    );
}

// SFL on #340: an error kept from a failed CLI sign-in came back on the row's next failure after the account had
// recovered.
#[gpui_kit::test]
fn a_recovered_account_forgets_its_old_sign_in_error(cx: &mut TestAppContext) {
    let cli = FakeCliSignIn::failing(codexbar_providers::cli_sign_in::CliSignInError::Failed);
    let (copilot, handle, _settings) = signed_out_copilot(cx, "failure-cli-recovered", cli);
    click(cx, handle, "cli-sign-in-Copilot-cp-1");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(exists(cx, handle, "cli-note-Copilot-cp-1"));
    // Signed in outside CodexBar, then Retry: the row goes.
    copilot.set(Some(0.3));
    click(cx, handle, "retry-Copilot-cp-1");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(!visible(cx, handle, "cli-sign-in-Copilot-cp-1"), "recovered");
    // Signed out again later: a new failure, with nothing said about a sign-in yet.
    copilot.set(None);
    cx.update(SettingsHub::request_refresh);
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "cli-sign-in-Copilot-cp-1"), "failing again");
    assert!(!exists(cx, handle, "cli-note-Copilot-cp-1"), "no note from before");
}

// SFL on #340: a Codex adapter on the Codex CLI's sign-in reports under its ChatGPT identity, which a signed-out
// CodexBar record can remember too. Its failure is the CLI record's, so the row runs the Codex CLI's sign-in.
#[gpui_kit::test]
fn a_codex_cli_failure_under_a_shared_identity_signs_in_the_cli(cx: &mut TestAppContext) {
    let cli = Arc::new(FakeCliSignIn::default());
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let settings = TempSettings::new(
        "failure-codex-shared-identity",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-cli", "providerId": "Codex", "displayLabel": "CLI", "enabled": true,
              "authenticationMethod": "Automatic" },
            { "id": "cx-oauth", "providerId": "Codex", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "codex-shared" } ] }"#,
    );
    let codex =
        FakeProvider::for_record(Provider::Codex, "codex-shared", "cx-cli").failing_with(ProviderError::Expired {
            hint: "Sign in to the Codex CLI with ChatGPT.",
        });
    let dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        visible(cx, handle, "cli-sign-in-ChatGPT · Codex-codex-shared"),
        "the Codex CLI's sign-in"
    );
    assert!(
        !visible(cx, handle, "sign-in-ChatGPT · Codex-codex-shared"),
        "not the signed-out record's CodexBar sign-in"
    );
    let target = cx.update(|cx| {
        dashboard
            .read(cx)
            .settings_target_record("ChatGPT · Codex", Some("codex-shared".into()), cx)
    });
    assert_eq!(target.as_deref(), Some("cx-cli"));
}

// SFL on #340: an expired Gemini Apps website session offered Connect Antigravity…, which doesn't renew it.
#[gpui_kit::test]
fn an_expired_gemini_apps_session_offers_only_settings(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-gemini-website",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gm-1", "providerId": "Gemini", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "Automatic" } ] }"#,
    );
    let gemini = FakeProvider::for_account(Provider::Gemini, "gm-1", None).failing_with(ProviderError::Expired {
        hint: codexbar_providers::gemini_apps::SIGN_IN_HINT,
    });
    let _dashboard = open_live(cx, &settings, vec![gemini]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(!visible(cx, handle, "sign-in-Gemini-gm-1"), "no Connect Antigravity…");
    assert!(
        visible(cx, handle, "fix-Gemini-gm-1"),
        "Open settings, where the session can be forgotten"
    );
}

// SFL on #340: X Subscription reads the Grok CLI's sign-in, and its row had no way to run it.
#[gpui_kit::test]
fn a_signed_out_x_subscription_runs_the_grok_cli_s_sign_in(cx: &mut TestAppContext) {
    let cli = Arc::new(FakeCliSignIn::default());
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let settings = TempSettings::new(
        "failure-x-subscription",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "xs-1", "providerId": "XSubscription", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "Automatic" } ] }"#,
    );
    let x = FakeProvider::for_account(Provider::XSubscription, "xs-1", None).failing_with(ProviderError::NotSignedIn {
        hint: "Sign in to Grok in CodexBar settings.",
    });
    let _dashboard = open_live(cx, &settings, vec![x]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "cli-sign-in-X Subscription-xs-1");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![codexbar_providers::cli_sign_in::Cli::Grok]
    );
}

// CodexBar signs Cursor in on Windows and Linux only; on macOS its sign-in reports itself unsupported.
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn a_cursor_app_account_can_move_to_codexbar_s_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-switch-sign-in",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cu-1", "providerId": "Cursor", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "Automatic" } ] }"#,
    );
    let cursor = FakeProvider::for_account(Provider::Cursor, "cu-1", None).failing_with(ProviderError::NotSignedIn {
        hint: "Sign in to the Cursor app.",
    });
    let dashboard = open_live(cx, &settings, vec![cursor]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        !visible(cx, handle, "cli-sign-in-Cursor-cu-1"),
        "CodexBar can't start the Cursor app's sign-in"
    );
    click(cx, handle, "switch-sign-in-Cursor-cu-1");
    assert_eq!(cx.update(|cx| dashboard.read(cx).view()), DashboardView::Settings);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        visible(cx, handle, "account-save"),
        "the account's dialog, to choose OAuth"
    );
}

/// Copilot's one adapter for every account, as in production: Alice signed in through CodexBar (or failing too, with
/// `alice_fails`), Bob failing on the GitHub CLI.
struct CopilotUsers {
    alice_fails: bool,
}

impl UsageProvider for CopilotUsers {
    fn name(&self) -> &'static str {
        Provider::Copilot.display_name()
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for outcomes")
    }

    fn fetch_outcomes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        let alice = codexbar_providers::copilot::account_id("alice");
        Ok(vec![
            if self.alice_fails {
                codexbar_providers::AccountOutcome::Failed {
                    account: alice,
                    label: Some("alice".into()),
                    error: ProviderError::NotSignedIn { hint: "Sign in again." },
                }
            } else {
                codexbar_providers::AccountOutcome::Fresh(AccountSnapshot::new(
                    alice,
                    Provider::Copilot,
                    Vec::new(),
                    now,
                ))
            },
            codexbar_providers::AccountOutcome::Failed {
                account: codexbar_providers::copilot::account_id("bob"),
                label: Some("bob".into()),
                error: ProviderError::NotSignedIn {
                    hint: "Sign in to the GitHub CLI for this account.",
                },
            },
        ])
    }
}

/// Bob's failure row with Alice's OAuth record first and Bob's on the GitHub CLI, `bob` naming his user or not.
fn bob_fails_beside_alice(
    cx: &mut TestAppContext,
    name: &str,
    bob: &str,
    alice_fails: bool,
) -> (Entity<Dashboard>, AnyWindowHandle, TempSettings) {
    let settings = TempSettings::new(
        name,
        &format!(
            r#"{{ "accountConfigurationVersion": 1, "accounts": [
                {{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
                  "authenticationMethod": "OAuth", "externalAccountId": "alice" }},
                {{ "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": true,
                  "authenticationMethod": "CommandLine"{bob} }} ] }}"#
        ),
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (dashboard, handle, settings)
}

// Codex on #340: Copilot's one adapter reports every account, so a failed account must be found by the account it
// reported, not the provider's first record (Alice's, which CodexBar signs in).
#[gpui_kit::test]
fn one_copilot_user_failing_gets_its_own_record_s_sign_in(cx: &mut TestAppContext) {
    let (dashboard, handle, _settings) =
        bob_fails_beside_alice(cx, "failure-copilot-bob", r#", "externalAccountId": "bob""#, false);
    assert!(
        visible(cx, handle, "cli-sign-in-Copilot-bob"),
        "Bob signs the GitHub CLI in"
    );
    assert!(
        !visible(cx, handle, "sign-in-Copilot-bob"),
        "not Alice's CodexBar sign-in"
    );
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(target.as_deref(), Some("cp-bob"));
}

#[gpui_kit::test]
fn a_failed_copilot_user_no_record_names_skips_records_owning_others(cx: &mut TestAppContext) {
    let (dashboard, handle, _settings) = bob_fails_beside_alice(cx, "failure-copilot-unnamed", "", false);
    assert!(visible(cx, handle, "cli-sign-in-Copilot-bob"));
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(
        target.as_deref(),
        Some("cp-bob"),
        "not Alice's, which owns her own account"
    );
}

// Codex on #340: with Alice and Bob both failing in one refresh, each row's buttons act on their own account.
#[gpui_kit::test]
fn two_failing_copilot_users_each_sign_in_their_own_account(cx: &mut TestAppContext) {
    let cli = Arc::new(FakeCliSignIn::default());
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let (_dashboard, handle, _settings) =
        bob_fails_beside_alice(cx, "failure-copilot-both", r#", "externalAccountId": "bob""#, true);
    assert!(visible(cx, handle, "sign-in-Copilot-alice"), "Alice's CodexBar sign-in");
    assert!(
        visible(cx, handle, "cli-sign-in-Copilot-bob"),
        "Bob's GitHub CLI sign-in"
    );
    click(cx, handle, "cli-sign-in-Copilot-bob");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![codexbar_providers::cli_sign_in::Cli::GitHub],
        "Bob's button ran Bob's sign-in, not Alice's"
    );
}

// SFL on #340: CodexBar's own sign-in only for a record the failure names. A GitHub CLI user the Command line record
// discovered fails beside an OAuth record that was never signed in, which owns nothing: the row runs the GitHub CLI's
// sign-in, not the OAuth record's.
#[gpui_kit::test]
fn a_discovered_github_cli_user_never_gets_an_oauth_record_s_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-copilot-discovered",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-oauth", "providerId": "Copilot", "displayLabel": "New", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    // Codex on #340: the switch moves the Command line record the help picked, not the OAuth record Settings would
    // open first.
    let switch = cx.update(|cx| dashboard.read(cx).switch_target_record("Copilot", None, cx));
    assert_eq!(switch.as_deref(), Some("cp-cli"));
    assert!(
        visible(cx, handle, "cli-sign-in-Copilot-bob"),
        "Bob signs the GitHub CLI in"
    );
    assert!(
        !visible(cx, handle, "sign-in-Copilot-bob"),
        "not the unrelated OAuth record's sign-in"
    );
}

// SFL on #340: an expired OpenCode cookie (the provider-wide adapter) beside an OpenCode OAuth record gets no OAuth
// sign-in; Open settings stays its fix.
#[gpui_kit::test]
fn an_expired_opencode_cookie_never_starts_another_record_s_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-opencode-cookie",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-oauth", "providerId": "OpenCodeGo", "displayLabel": "Console", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "oc-cookie", "providerId": "OpenCodeGo", "displayLabel": "Cookie", "enabled": true,
              "authenticationMethod": "BrowserSession" } ] }"#,
    );
    let cookie = FakeProvider::new(Provider::OpenCode, "opencode", None).failing_with(ProviderError::Expired {
        hint: "Update the dashboard auth cookie.",
    });
    let _dashboard = open_live(cx, &settings, vec![cookie]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "fix-OpenCode Go + Zen"), "Open settings stays");
    assert!(
        !visible(cx, handle, "sign-in-OpenCode Go + Zen"),
        "no OAuth for the Console record"
    );
}

// SFL on #340: a disabled OAuth record that remembers Bob never takes his GitHub CLI failure.
#[gpui_kit::test]
fn a_disabled_record_never_takes_a_live_copilot_user_s_failure(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-copilot-disabled",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-old", "providerId": "Copilot", "displayLabel": "Old", "enabled": false,
              "authenticationMethod": "OAuth", "externalAccountId": "bob" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        visible(cx, handle, "cli-sign-in-Copilot-bob"),
        "the GitHub CLI's sign-in"
    );
    assert!(
        !visible(cx, handle, "sign-in-Copilot-bob"),
        "not the disabled record's OAuth"
    );
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(target.as_deref(), Some("cp-cli"));
}

// SFL on #340: a discovered GitHub CLI user's switch searched every record again and opened a record naming another
// user, which Settings' target had skipped.
#[gpui_kit::test]
fn a_discovered_user_s_switch_never_opens_another_user_s_record(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-copilot-switch-other",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-oauth", "providerId": "Copilot", "displayLabel": "New", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-all", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let switch = cx.update(|cx| dashboard.read(cx).switch_target_record("Copilot", None, cx));
    assert_eq!(switch.as_deref(), Some("cp-all"), "the discovery record, not Alice's");
}

/// Copilot's one adapter with the organization card "acme" failing, as when the token it was read with is gone.
struct OrgFails;

impl UsageProvider for OrgFails {
    fn name(&self) -> &'static str {
        Provider::Copilot.display_name()
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for outcomes")
    }

    fn fetch_outcomes(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        Ok(vec![codexbar_providers::AccountOutcome::Failed {
            account: codexbar_providers::copilot::org_account_id("acme"),
            label: Some("acme".into()),
            error: ProviderError::NotSignedIn {
                hint: "Sign in to the GitHub CLI for this account.",
            },
        }])
    }
}

/// The "acme" card failing with `records` (JSON) configured.
fn acme_fails(cx: &mut TestAppContext, name: &str, records: &str) -> (AnyWindowHandle, TempSettings) {
    let settings = TempSettings::new(
        name,
        &format!(r#"{{ "accountConfigurationVersion": 1, "accounts": [ {records} ] }}"#),
    );
    let _dashboard = open_live_fixed(cx, &settings, vec![Arc::new(OrgFails) as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (handle, settings)
}

// SFL on #340: an organization card two users bill is read with whichever token works, so its failure isn't the
// OAuth user's just because that record holds a token; the row offers no one's sign-in.
#[gpui_kit::test]
fn an_organization_card_two_users_bill_offers_no_one_s_sign_in(cx: &mut TestAppContext) {
    let (handle, _settings) = acme_fails(
        cx,
        "failure-copilot-org-shared",
        r#"{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
             "authenticationMethod": "OAuth", "externalAccountId": "alice", "copilotOrganization": "acme" },
           { "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": true,
             "authenticationMethod": "CommandLine", "externalAccountId": "bob", "copilotOrganization": "acme" }"#,
    );
    assert!(!visible(cx, handle, "sign-in-Copilot-acme") && !visible(cx, handle, "cli-sign-in-Copilot-acme"));
    assert!(visible(cx, handle, "fix-Copilot-acme"), "Open settings stays");
}

// SFL on #342: Copilot reads an organization with a token CodexBar signed in for its billing user before the GitHub
// CLI's, so the card's failure is that sign-in's even when only the Command line record sets the organization. The
// GitHub CLI's sign-in wouldn't fix it, and CodexBar's is refused while another record names the same user, so the
// row offers neither; Open settings goes to the OAuth record.
#[gpui_kit::test]
fn an_organization_card_read_with_codexbar_s_token_offers_no_sign_in_that_cannot_fix_it(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-copilot-org-token",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-oauth", "providerId": "Copilot", "displayLabel": "OAuth", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "CLI", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "Alice", "copilotOrganization": "acme" } ] }"#,
    );
    let store = MemoryCredentialStore::default();
    codexbar_store::credentials::write_long(&store, "cp-oauth", "gho_test_token").unwrap();
    let dashboard = open_live_dyn(cx, &settings, vec![Arc::new(OrgFails) as Arc<dyn UsageProvider>], store);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(!visible(cx, handle, "cli-sign-in-Copilot-acme"), "not the GitHub CLI's");
    assert!(
        !visible(cx, handle, "sign-in-Copilot-acme"),
        "CodexBar's would be refused"
    );
    assert!(visible(cx, handle, "fix-Copilot-acme"), "Open settings stays");
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(target.as_deref(), Some("cp-oauth"), "the record whose token failed");
}

// Codex on #342: one GitHub user can sign several GitHub Billing records in, one per organization, so an expired one
// keeps its sign-in.
#[gpui_kit::test]
fn a_github_billing_record_beside_another_for_the_same_user_keeps_its_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-billing-same-user",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Acme", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice", "githubBillingOrganization": "acme" },
            { "id": "gb-2", "providerId": "GitHubBilling", "displayLabel": "Beta", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice", "githubBillingOrganization": "beta" } ] }"#,
    );
    let billing =
        FakeProvider::for_account(Provider::GitHubBilling, "gb-1", None).failing_with(ProviderError::Expired {
            hint: "Sign in to GitHub Billing in CodexBar settings.",
        });
    let _dashboard = open_live(cx, &settings, vec![billing]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "sign-in-GitHub Billing-gb-1"), "CodexBar's sign-in");
}

// SFL on #342: a signed-out OAuth record keeps its username and organization, so it still bills the card, but Copilot
// reads the card with the GitHub CLI's token; the row runs the GitHub CLI's sign-in, through the record discovering
// every GitHub CLI user.
#[gpui_kit::test]
fn an_organization_card_read_with_the_github_cli_s_token_offers_its_sign_in(cx: &mut TestAppContext) {
    let cli = Arc::new(FakeCliSignIn::default());
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let (handle, _settings) = acme_fails(
        cx,
        "failure-copilot-org-cli",
        r#"{ "id": "cp-oauth", "providerId": "Copilot", "displayLabel": "OAuth", "enabled": true,
             "authenticationMethod": "OAuth", "externalAccountId": "alice", "copilotOrganization": "acme" },
           { "id": "cp-all", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
             "authenticationMethod": "CommandLine" }"#,
    );
    assert!(
        !visible(cx, handle, "sign-in-Copilot-acme"),
        "not the signed-out OAuth record's"
    );
    click(cx, handle, "cli-sign-in-Copilot-acme");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![codexbar_providers::cli_sign_in::Cli::GitHub]
    );
}

// SFL on #342: a row left from before its record was switched off (no refresh yet) offers no sign-in for it, nor for
// a sibling that remembers the same identity.
#[gpui_kit::test]
fn a_row_left_from_a_switched_off_record_offers_no_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-codex-disabled-record",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-cli", "providerId": "Codex", "displayLabel": "CLI", "enabled": false,
              "authenticationMethod": "Automatic" },
            { "id": "cx-oauth", "providerId": "Codex", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "codex-shared" } ] }"#,
    );
    let codex =
        FakeProvider::for_record(Provider::Codex, "codex-shared", "cx-cli").failing_with(ProviderError::Expired {
            hint: "Sign in to the Codex CLI with ChatGPT.",
        });
    let _dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        visible(cx, handle, "retry-ChatGPT · Codex-codex-shared"),
        "the row is there"
    );
    assert!(!visible(cx, handle, "cli-sign-in-ChatGPT · Codex-codex-shared"));
    assert!(!visible(cx, handle, "sign-in-ChatGPT · Codex-codex-shared"));
}

/// Switches Bob's Copilot record (`bob_fails_beside_alice`) on or off, as Settings does.
fn switch_bob(cx: &mut TestAppContext, on: bool) {
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let record = settings.accounts().iter().find(|a| a.id == "cp-bob").cloned().unwrap();
            settings.upsert(codexbar_store::settings::AccountRecord { enabled: on, ..record })
        })
    })
    .unwrap();
}

// SFL on #342 (#343): Copilot's one adapter outlives a switched-off user. A result that still reports them (a refresh
// that started before the switch, SFL on #344) shows no row for them, so nothing offers the GitHub CLI's sign-in, which
// help would fall back to, or a switch.
#[gpui_kit::test]
fn a_switched_off_copilot_user_gets_no_row_or_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-copilot-bob-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": false,
              "authenticationMethod": "CommandLine", "externalAccountId": "bob" } ] }"#,
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(!visible(cx, handle, "retry-Copilot-bob"), "no failure row");
    assert!(!visible(cx, handle, "cli-sign-in-Copilot-bob"), "no GitHub CLI sign-in");
    assert!(!visible(cx, handle, "sign-in-Copilot-bob"));
    assert!(!visible(cx, handle, "switch-sign-in-Copilot-bob"));
    let switch = cx.update(|cx| dashboard.read(cx).switch_target_record("Copilot", None, cx));
    assert_eq!(switch, None);
    let ids = ids(cx, &dashboard);
    assert!(
        !ids.contains(&codexbar_providers::copilot::account_id("bob").as_str().to_owned()),
        "no usage row"
    );
    assert!(ids.contains(&codexbar_providers::copilot::account_id("alice").as_str().to_owned()));
}

// SFL on #342 (#343): switching a Copilot user off drops their row at once, with what it said about its sign-in, so
// switching them on again starts without the old note.
#[gpui_kit::test]
fn a_switched_off_copilot_user_s_row_goes_and_returns_without_its_old_note(cx: &mut TestAppContext) {
    let cli = FakeCliSignIn::failing(codexbar_providers::cli_sign_in::CliSignInError::Failed);
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let (dashboard, handle, _settings) = bob_fails_beside_alice(
        cx,
        "failure-copilot-bob-toggle",
        r#", "externalAccountId": "bob""#,
        false,
    );
    let render = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    click(cx, handle, "cli-sign-in-Copilot-bob");
    render(cx);
    assert!(
        visible(cx, handle, "cli-note-Copilot-bob"),
        "the failed sign-in says so"
    );
    switch_bob(cx, false);
    render(cx);
    assert!(!visible(cx, handle, "retry-Copilot-bob"), "the row goes at once");
    assert!(!visible(cx, handle, "cli-note-Copilot-bob"));
    let bob = codexbar_providers::copilot::account_id("bob").as_str().to_owned();
    assert!(!ids(cx, &dashboard).contains(&bob), "with its usage row (SFL on #344)");
    // Codex on #344: switched on again, Bob is fetched at once, though Copilot's one adapter never went away (no
    // Refresh, no automatic refresh needed).
    switch_bob(cx, true);
    cx.run_until_parked();
    render(cx);
    assert!(visible(cx, handle, "retry-Copilot-bob"), "back at once");
    assert!(ids(cx, &dashboard).contains(&bob));
    assert!(!visible(cx, handle, "cli-note-Copilot-bob"), "without the old note");
}

/// Clicks `id` without letting anything it starts run yet: a CLI sign-in's console stays open.
fn click_unparked(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &'static str) {
    let id: gpui_kit::ElementId = id.into();
    cx.update_window(handle, |_, window, cx| window.click(id, cx)).unwrap();
}

// SFL on #342 (#343): a row switched off and on while its CLI sign-in runs leaves the CLI busy, so the row that comes
// back can't start a second sign-in of the same profile; the first one's late failure leaves no note.
#[gpui_kit::test]
fn a_row_switched_off_and_on_leaves_its_cli_sign_in_running(cx: &mut TestAppContext) {
    use codexbar_providers::cli_sign_in::Cli;
    let cli = FakeCliSignIn::failing(codexbar_providers::cli_sign_in::CliSignInError::Failed);
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let (dashboard, handle, _settings) = bob_fails_beside_alice(
        cx,
        "failure-copilot-bob-running",
        r#", "externalAccountId": "bob""#,
        false,
    );
    let busy = |cx: &mut TestAppContext| cx.update(|cx| dashboard.read(cx).cli_signing_in(Cli::GitHub));
    click_unparked(cx, handle, "cli-sign-in-Copilot-bob");
    assert!(busy(cx));
    switch_bob(cx, false);
    switch_bob(cx, true);
    assert!(busy(cx), "switched off and on, its console is still open");
    // It ends while the row is gone: the CLI is free, and no note is left for the row's next failure.
    cx.run_until_parked();
    assert!(!busy(cx));
    assert_eq!(cli.runs.lock().unwrap().len(), 1, "one sign-in");
    refresh(cx, &dashboard);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "retry-Copilot-bob"));
    assert!(!visible(cx, handle, "cli-note-Copilot-bob"));
}

// SFL on #344: a CLI signs in one profile, so while one row's sign-in runs, another row of the same CLI (a row that came
// back under another id, or another of its users) waits for it instead of opening a second console.
#[gpui_kit::test]
fn a_cli_signs_in_from_one_row_at_a_time(cx: &mut TestAppContext) {
    let cli = Arc::new(FakeCliSignIn::default());
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let settings = TempSettings::new(
        "failure-copilot-one-cli",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "bob" } ] }"#,
    );
    let _dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: true }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click_unparked(cx, handle, "cli-sign-in-Copilot-alice");
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click_unparked(cx, handle, "cli-sign-in-Copilot-bob");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![codexbar_providers::cli_sign_in::Cli::GitHub],
        "Bob's click waited for Alice's sign-in"
    );
    // Once it ended, the CLI signs in again from any row.
    click(cx, handle, "cli-sign-in-Copilot-bob");
    assert_eq!(cli.runs.lock().unwrap().len(), 2);
}

// SFL round 2 on #344: a named Copilot user removed while a refresh runs has their history deleted, and the refresh's
// fresh usage for them is taken out of history again rather than dropped from the screen first.
#[gpui_kit::test]
fn a_copilot_user_removed_during_a_refresh_keeps_their_history_deleted(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-remove-in-flight",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "bob" } ] }"#,
    );
    // Copilot's adapter keeps answering for Bob, like a fetch that started before he was removed.
    let alice = FakeProvider::new(Provider::Copilot, "copilot-alice", Some(0.3));
    let bob = FakeProvider::new(Provider::Copilot, "copilot-bob", Some(0.5));
    let dashboard = open_live(cx, &settings, vec![alice, bob]);
    cx.run_until_parked();
    assert_eq!(history_points(cx, &dashboard, "copilot-bob", "weekly"), 1);
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.remove("cp-bob");
            Ok(())
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!ids(cx, &dashboard).contains(&"copilot-bob".to_owned()));
    assert_eq!(
        history_points(cx, &dashboard, "copilot-bob", "weekly"),
        0,
        "the refresh's samples are deleted again"
    );
    assert_eq!(
        history_points(cx, &dashboard, "copilot-alice", "weekly"),
        1,
        "Alice's are kept (the same usage again records nothing new)"
    );
}

// SFL round 2 on #344: a named Copilot account's placeholder stays when Copilot fails as a whole before its first
// result; it stands for the provider, not an account Copilot stopped reading.
#[gpui_kit::test]
fn a_failed_copilot_keeps_its_placeholder(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-placeholder-failed",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "bob" } ] }"#,
    );
    let copilot =
        FakeProvider::new(Provider::Copilot, "copilot-bob", None).failing_with(ProviderError::Http { status: 503 });
    let dashboard = open_live(cx, &settings, vec![copilot]);
    assert_eq!(ids(cx, &dashboard), vec!["pending:copilot"]);
    cx.run_until_parked();
    assert_eq!(ids(cx, &dashboard), vec!["pending:copilot"], "still there, unavailable");
}

// SFL round 4 on #344: GitHub CLI discovery reads the GitHub CLI's users, not CodexBar's own sign-ins. Switching off
// Alice's CodexBar sign-in takes her rows away though a discovery record is on; Bob, whom discovery reads, stays.
#[gpui_kit::test]
fn discovery_doesn_t_keep_a_switched_off_codexbar_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-discovery-oauth-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: true }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    let render = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };
    render(cx);
    assert!(visible(cx, handle, "retry-Copilot-alice"));
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let record = settings
                .accounts()
                .iter()
                .find(|a| a.id == "cp-alice")
                .cloned()
                .unwrap();
            settings.upsert(codexbar_store::settings::AccountRecord {
                enabled: false,
                ..record
            })
        })
    })
    .unwrap();
    render(cx);
    let (alice, bob) = ["alice", "bob"]
        .map(|user| codexbar_providers::copilot::account_id(user).as_str().to_owned())
        .into();
    assert!(
        !visible(cx, handle, "retry-Copilot-alice"),
        "Alice's failure row goes at once"
    );
    assert!(!ids(cx, &dashboard).contains(&alice), "with her usage row");
    assert!(
        visible(cx, handle, "retry-Copilot-bob"),
        "Bob, a GitHub CLI user, stays"
    );
    assert!(ids(cx, &dashboard).contains(&bob));
}

/// Copilot's one adapter when only Bob is read, failing as a whole: its last good rows stay, marked failed.
fn copilot_down() -> Arc<dyn UsageProvider> {
    FakeProvider::new(Provider::Copilot, "copilot-bob", None).failing_with(ProviderError::Http { status: 503 })
        as Arc<dyn UsageProvider>
}

// SFL round 5 on #344: Alice's CodexBar sign-in switched off while a refresh runs doesn't come back with that refresh's
// results, though a discovery record is on, nor stay when the next refresh fails as a whole and keeps the last rows.
#[gpui_kit::test]
fn a_codexbar_sign_in_switched_off_during_a_refresh_stays_gone(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-oauth-off-in-flight",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    // While Alice's record is on, Copilot reads her (failing); after, the GitHub CLI's Bob only, and Copilot is down.
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: true });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on { users.clone() } else { copilot_down() }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let record = settings
                .accounts()
                .iter()
                .find(|a| a.id == "cp-alice")
                .cloned()
                .unwrap();
            settings.upsert(codexbar_store::settings::AccountRecord {
                enabled: false,
                ..record
            })
        })
    })
    .unwrap();
    assert!(!ids(cx, &dashboard).contains(&alice), "gone at once");
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "the running refresh doesn't bring her back"
    );
    assert!(!visible(cx, handle, "retry-Copilot-alice"));
}

// SFL round 5 on #344: a user the GitHub CLI shows through discovery stays when an unrelated setting is saved, though a
// switched-off CodexBar sign-in names them too. Only the change that switches a sign-in off takes its rows away.
#[gpui_kit::test]
fn an_unrelated_settings_change_keeps_a_discovered_user(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-discovered-unrelated-change",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": false,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "the GitHub CLI's Alice, through discovery"
    );
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let record = settings.accounts().iter().find(|a| a.id == "cp-cli").cloned().unwrap();
            settings.upsert(codexbar_store::settings::AccountRecord {
                label: "Everyone".into(),
                ..record
            })
        })
    })
    .unwrap();
    assert!(ids(cx, &dashboard).contains(&alice), "an unrelated change keeps her");
    cx.run_until_parked();
    assert!(ids(cx, &dashboard).contains(&alice));
}

/// Switches the Copilot record `id` off.
fn switch_off(cx: &mut TestAppContext, id: &str) {
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let record = settings.accounts().iter().find(|a| a.id == id).cloned().unwrap();
            settings.upsert(codexbar_store::settings::AccountRecord {
                enabled: false,
                ..record
            })
        })
    })
    .unwrap();
}

// SFL round 6 on #344 (#346): Alice on a named Command line record and through discovery keeps her last good row when
// the named record is switched off. Discovery reads her through the GitHub CLI as that record did, so the refresh that
// follows, rate-limited here, still has her row to keep.
#[gpui_kit::test]
fn a_switched_off_redundant_copilot_record_keeps_its_user_s_row(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-redundant-record-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    // Alice while her record is on; then GitHub rate-limits Copilot as a whole.
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on {
            users.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    switch_off(cx, "cp-alice");
    assert!(ids(cx, &dashboard).contains(&alice), "discovery still reads her");
    refresh(cx, &dashboard);
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "the rate-limited refresh keeps her last good row"
    );
    assert!(matches!(state(cx, &dashboard, &alice), AccountState::Failed(_)));
}

/// Alice's last good row from Copilot under `records` (with a discovery record), then GitHub rate-limiting Copilot as a
/// whole once `change` has switched off or removed every record naming her: whether her row is still shown. A CodexBar
/// sign-in among the records, `cp-alice`, has a saved token.
fn alice_kept_after(cx: &mut TestAppContext, name: &str, records: &str, change: fn(&mut TestAppContext)) -> bool {
    alice_kept_after_with(cx, name, records, true, change)
}

/// `alice_kept_after`, with `cp-alice`'s token saved only when `signed_in`: a CodexBar sign-in without one reads
/// nothing of its own (#350).
fn alice_kept_after_with(
    cx: &mut TestAppContext,
    name: &str,
    records: &str,
    signed_in: bool,
    change: fn(&mut TestAppContext),
) -> bool {
    let settings = TempSettings::new(
        name,
        &format!(
            r#"{{ "accountConfigurationVersion": 1, "accounts": [ {records},
                {{ "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
                  "authenticationMethod": "CommandLine" }} ] }}"#
        ),
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_named = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.enabled && record.external_id.as_deref() == Some("alice"));
        // Copilot's adapter fetches Alice with her CodexBar sign-in while that record is on and has a token.
        let signed_in_on =
            signed_in
                && hub.settings().accounts().iter().any(|record| {
                    record.id == "cp-alice" && record.enabled && crate::github_sign_in::is_managed(record)
                });
        vec![if alice_named && signed_in_on {
            SignedInAs::alice(users.clone())
        } else if alice_named {
            users.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        }]
    });
    let store = MemoryCredentialStore::default();
    if signed_in {
        codexbar_store::credentials::write_long(&store, "cp-alice", "gho_alice").unwrap();
    }
    let dashboard = open_live_factory(cx, &settings, factory, store);
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    change(cx);
    refresh(cx, &dashboard);
    ids(cx, &dashboard).contains(&alice)
}

// SFL on #348: Alice on a CodexBar sign-in and on a Command line record is fetched with CodexBar's token. Removing both
// records, as Reset Accounts does, takes her row away though discovery is on: it isn't one discovery reads.
#[gpui_kit::test]
fn removing_a_codexbar_sign_in_a_command_line_record_shares_drops_its_row(cx: &mut TestAppContext) {
    let records = r#"{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
          "authenticationMethod": "OAuth", "externalAccountId": "alice" },
        { "id": "cp-alice-cli", "providerId": "Copilot", "displayLabel": "Alice (CLI)", "enabled": true,
          "authenticationMethod": "CommandLine", "externalAccountId": "alice" }"#;
    let kept = alice_kept_after(cx, "copilot-shared-user-removed", records, |cx| {
        cx.update(|cx| {
            SettingsHub::update(cx, |settings| {
                settings.remove("cp-alice");
                settings.remove("cp-alice-cli");
                Ok(())
            })
        })
        .unwrap();
    });
    assert!(!kept, "the removed sign-in's usage doesn't stay");
}

// SFL on #348: a Command line record that bills Alice's organization puts its credits on her row too. Switching it off
// takes that row away though discovery is on; discovery reads her without the billing.
#[gpui_kit::test]
fn switching_off_a_billing_command_line_record_drops_its_user_s_row(cx: &mut TestAppContext) {
    let records = r#"{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
          "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme",
          "copilotEnterprise": "acme-ent" }"#;
    let kept = alice_kept_after(cx, "copilot-billing-record-off", records, |cx| {
        switch_off(cx, "cp-alice")
    });
    assert!(!kept, "the row with the record's billing doesn't stay");
}

// SFL round 2 on #348: an organization billed on its own (Copilot Business) changes only its card, not Alice's row.
// Switching that record off keeps her row while discovery is on.
#[gpui_kit::test]
fn switching_off_a_business_billing_record_keeps_its_user_s_row(cx: &mut TestAppContext) {
    let records = r#"{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
          "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" }"#;
    let kept = alice_kept_after(cx, "copilot-business-record-off", records, |cx| {
        switch_off(cx, "cp-alice")
    });
    assert!(kept, "discovery reads the same row for her");
}

// SFL round 2 on #348: Alice's row was fetched with her CodexBar sign-in's token. Switching that sign-in off, then her
// Command line record, takes the row away though discovery is on: no fetch since read it the way discovery does.
#[gpui_kit::test]
fn switching_off_a_codexbar_sign_in_then_its_command_line_twin_drops_the_row(cx: &mut TestAppContext) {
    let records = r#"{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
          "authenticationMethod": "OAuth", "externalAccountId": "alice" },
        { "id": "cp-alice-cli", "providerId": "Copilot", "displayLabel": "Alice (CLI)", "enabled": true,
          "authenticationMethod": "CommandLine", "externalAccountId": "alice" }"#;
    let kept = alice_kept_after(cx, "copilot-sign-in-then-cli-off", records, |cx| {
        switch_off(cx, "cp-alice");
        switch_off(cx, "cp-alice-cli");
    });
    assert!(!kept, "the sign-in's usage doesn't stay");
}

// Codex on #348: Alice on two Command line records, one billing her enterprise, has that billing on her row.
// Removing both takes the row away though discovery is on and the other record billed nothing.
#[gpui_kit::test]
fn removing_a_billing_record_beside_an_unbilled_one_drops_its_user_s_row(cx: &mut TestAppContext) {
    let records = r#"{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
          "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
        { "id": "cp-alice-org", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": true,
          "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme",
          "copilotEnterprise": "acme-ent" }"#;
    let kept = alice_kept_after(cx, "copilot-billed-and-unbilled-removed", records, |cx| {
        cx.update(|cx| {
            SettingsHub::update(cx, |settings| {
                settings.remove("cp-alice");
                settings.remove("cp-alice-org");
                Ok(())
            })
        })
        .unwrap();
    });
    assert!(!kept, "the row with the removed billing doesn't stay");
}

// SFL round 3 on #348: switching off a named Command line record while discovery is on keeps Alice's row, and still
// refreshes: the GitHub CLI no longer signed in to her, the refresh takes her row away.
#[gpui_kit::test]
fn a_kept_user_the_github_cli_no_longer_reads_goes_with_the_refresh(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-kept-user-signed-out",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    // Alice while her record is on; then the GitHub CLI reads Bob only.
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on {
            users.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-bob", Some(0.2)) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    switch_off(cx, "cp-alice");
    assert!(ids(cx, &dashboard).contains(&alice), "kept for discovery");
    cx.run_until_parked();
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "the change's own refresh shows discovery no longer finds her"
    );
}

// SFL round 3 on #348: Alice's row came from discovery. A named Command line record added for her, whose refresh is
// rate-limited, then switched off again, keeps that row: discovery read it.
#[gpui_kit::test]
fn a_discovered_row_stays_when_a_redundant_record_comes_and_goes(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-discovered-record-added-and-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    // Discovery's Alice until a record names her; from then on GitHub rate-limits Copilot.
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let named = hub.settings().accounts().iter().any(|record| record.id == "cp-alice");
        vec![if named {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        } else {
            users.clone()
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice), "discovery's Alice");
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let mut record = settings.accounts().iter().find(|a| a.id == "cp-cli").cloned().unwrap();
            record.id = "cp-alice".into();
            record.label = "Alice".into();
            record.external_id = Some("alice".into());
            settings.upsert(record)
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "the rate-limited refresh keeps her row"
    );
    switch_off(cx, "cp-alice");
    refresh(cx, &dashboard);
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "the row discovery read stays through the next rate-limited refresh"
    );
}

// SFL round 4 on #348: Alice's usage restored at start, under a named Command line record and discovery, stays when the
// startup refresh is rate-limited and the named record is then switched off: discovery reads the same row.
#[gpui_kit::test]
fn a_restored_row_discovery_reads_stays_when_its_redundant_record_goes(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-restored-redundant-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let saved = AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now());
    codexbar_store::snapshots::save_snapshots(&settings.0, &[saved]).unwrap();
    let limited =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::Http { status: 429 });
    let dashboard = open_live_fixed(cx, &settings, vec![limited as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    let alice = alice.as_str().to_owned();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "the restored row, through a rate-limited start"
    );
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "kept for discovery through the next rate-limited refresh"
    );
}

// SFL round 4 on #348: Alice kept for discovery after her named record is switched off goes when the GitHub CLI reads
// no user at all: Copilot then fails as a whole, not signed in, and discovery reads nobody.
#[gpui_kit::test]
fn a_kept_user_goes_when_the_github_cli_reads_no_one(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-kept-user-empty-roster",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on {
            users.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::NotSignedIn {
                hint: "Sign in to the GitHub CLI.",
            }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "no one signed in, so no one discovered"
    );
}

// SFL round 5 on #348: a user discovery alone shows keeps their last good row when Copilot fails as a whole, not
// signed in, as before: an older GitHub CLI fails this way when one of several logins expired.
#[gpui_kit::test]
fn a_discovered_user_keeps_their_row_when_copilot_says_not_signed_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-discovered-not-signed-in",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let signed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let failing = FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::NotSignedIn {
        hint: "Sign in to the GitHub CLI.",
    }) as Arc<dyn UsageProvider>;
    let switch = signed_out.clone();
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |_: &SettingsHub| {
        vec![if switch.load(std::sync::atomic::Ordering::SeqCst) {
            failing.clone()
        } else {
            users.clone()
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    signed_out.store(true, std::sync::atomic::Ordering::SeqCst);
    refresh(cx, &dashboard);
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "her last good usage stays, marked failed"
    );
}

// SFL round 5 on #348: a row restored at start whose user still has a switched-off CodexBar sign-in may hold that
// sign-in's usage. Switching off her Command line record takes it away, though discovery is on.
#[gpui_kit::test]
fn a_restored_row_a_codexbar_sign_in_may_have_read_goes_with_its_last_record(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-restored-oauth-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": false,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-alice-cli", "providerId": "Copilot", "displayLabel": "Alice (CLI)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let saved = AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now());
    codexbar_store::snapshots::save_snapshots(&settings.0, &[saved]).unwrap();
    let limited =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::Http { status: 429 });
    let dashboard = open_live_fixed(cx, &settings, vec![limited as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    let alice = alice.as_str().to_owned();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "restored, through a rate-limited start"
    );
    switch_off(cx, "cp-alice-cli");
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "not one discovery is known to read"
    );
}

// Codex on #348: a named record switched off while a refresh runs keeps its user for discovery. The running fetch,
// from before the change, reads her again, but that doesn't clear the mark: when the GitHub CLI then reads no one, her
// row goes.
#[gpui_kit::test]
fn a_fetch_from_before_the_change_leaves_a_kept_user_marked(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-kept-user-in-flight",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on {
            users.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::NotSignedIn {
                hint: "Sign in to the GitHub CLI.",
            }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    refresh(cx, &dashboard);
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "no one signed in, so no one discovered"
    );
}

// Codex on #348: a row restored at start whose user a switched-off record still bills an enterprise on may carry that
// billing's credits. Switching off her last named record takes it away, though discovery is on.
#[gpui_kit::test]
fn a_restored_row_a_switched_off_billing_record_may_have_filled_goes_with_its_last_record(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-restored-billing-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice-ent", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": false,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme",
              "copilotEnterprise": "acme-ent" },
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let saved = AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now());
    codexbar_store::snapshots::save_snapshots(&settings.0, &[saved]).unwrap();
    let limited =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::Http { status: 429 });
    let dashboard = open_live_fixed(cx, &settings, vec![limited as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    let alice = alice.as_str().to_owned();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "restored, through a rate-limited start"
    );
    switch_off(cx, "cp-alice");
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "not one discovery is known to read"
    );
}

// #350: Alice's row came from discovery. Her record then gets an enterprise's billing, and is switched off while the
// fetch that change started still runs: that fetch read her row with the billing, so it isn't the row discovery stands
// in for. Her last good row from discovery stays instead, through the rate-limited refresh that follows.
#[gpui_kit::test]
fn a_kept_row_keeps_its_last_good_usage_past_a_billed_fetch_from_before_the_change(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-kept-billed-in-flight",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    // The billed fetch's row says so, so the test tells it from her last good row (SFL round 1 on #351).
    let billed: Arc<dyn UsageProvider> = Arc::new(AliceNoted {
        note: Some("Shows Acme's AI credits."),
    });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let record = hub
            .settings()
            .accounts()
            .iter()
            .find(|record| record.id == "cp-alice")
            .cloned()
            .unwrap();
        vec![match (record.enabled, record.copilot_enterprise.is_some()) {
            (true, true) => billed.clone(),
            (true, false) => users.clone(),
            (false, _) => FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>,
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let mut record = settings
                .accounts()
                .iter()
                .find(|a| a.id == "cp-alice")
                .cloned()
                .unwrap();
            record.copilot_organization = Some("acme".into());
            record.copilot_enterprise = Some("acme-ent".into());
            settings.upsert(record)
        })
    })
    .unwrap();
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "her last good row stays through the rate-limited refresh"
    );
    assert!(!alice_notes(cx, &dashboard, "Acme"), "not the billed fetch's row");
}

// #350: a record for Alice added while discovery is on, and switched off before its first result came, found no row of
// hers to keep. Its late result, read the way discovery does, stays, but marked as kept: when the GitHub CLI then reads
// no one, her row goes.
#[gpui_kit::test]
fn a_record_switched_off_before_its_first_result_leaves_its_user_marked(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-first-result-after-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on {
            users.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::NotSignedIn {
                hint: "Sign in to the GitHub CLI.",
            }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(!ids(cx, &dashboard).contains(&alice), "no one signed in yet");
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let mut record = settings.accounts().iter().find(|a| a.id == "cp-cli").cloned().unwrap();
            record.id = "cp-alice".into();
            record.label = "Alice".into();
            record.external_id = Some("alice".into());
            settings.upsert(record)
        })
    })
    .unwrap();
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "no one signed in, so no one discovered"
    );
}

// #350: Alice's row, saved with a note that it wasn't read the way discovery reads it (a CodexBar sign-in for her read
// it, removed before this start), goes when her Command line record is switched off, though discovery is on and no
// record left says how her row was read.
#[gpui_kit::test]
fn a_restored_row_read_by_a_sign_in_removed_before_the_start_goes_with_its_last_record(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-restored-removed-oauth",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice-cli", "providerId": "Copilot", "displayLabel": "Alice (CLI)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let saved = AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now());
    codexbar_store::snapshots::save_discovered_snapshots(&settings.0, &[saved], &[]).unwrap();
    let limited =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::Http { status: 429 });
    let dashboard = open_live_fixed(cx, &settings, vec![limited as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    let alice = alice.as_str().to_owned();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "restored, through a rate-limited start"
    );
    switch_off(cx, "cp-alice-cli");
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "its saved note says discovery didn't read it"
    );
}

// #350: a Copilot row discovery read is saved with a note saying so, for the next start.
#[gpui_kit::test]
fn a_discovered_row_is_saved_as_one(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-discovered-saved",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let _dashboard = open_live_fixed(cx, &settings, vec![users]);
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert_eq!(
        codexbar_store::snapshots::load_discovered(&settings.0),
        Some(vec![alice])
    );
}

// #350: a CodexBar sign-in for Alice with no saved token reads nothing of its own: Copilot reads her through the GitHub
// CLI, as discovery does. Switching that record off keeps her row while discovery is on.
#[gpui_kit::test]
fn switching_off_a_codexbar_sign_in_without_a_token_keeps_its_user_s_row(cx: &mut TestAppContext) {
    let records = r#"{ "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
          "authenticationMethod": "OAuth", "externalAccountId": "alice" }"#;
    let kept = alice_kept_after_with(cx, "copilot-tokenless-sign-in-off", records, false, |cx| {
        switch_off(cx, "cp-alice")
    });
    assert!(kept, "discovery reads the same row for her");
}

/// Copilot reading Alice without a seat of her own: her row says it shows Acme's AI credits, as a record billing that
/// organization on its own makes it.
struct SeatlessAlice;

impl UsageProvider for SeatlessAlice {
    fn name(&self) -> &'static str {
        Provider::Copilot.display_name()
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for outcomes")
    }

    fn fetch_outcomes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        Ok(vec![codexbar_providers::AccountOutcome::Fresh(
            AccountSnapshot::new(
                codexbar_providers::copilot::account_id("alice"),
                Provider::Copilot,
                Vec::new(),
                now,
            )
            .with_label("alice")
            .with_message("No Copilot seat on this account. It shows acme's AI credits."),
        )])
    }
}

// #350: Alice has no seat, so her row says it shows the organization's credits her record bills on its own. Switching
// that record off takes the row away, though discovery is on: discovery reports her missing seat instead.
#[gpui_kit::test]
fn switching_off_a_business_billing_record_drops_a_seatless_user_s_row(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-seatless-business-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let seatless: Arc<dyn UsageProvider> = Arc::new(SeatlessAlice);
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on {
            seatless.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    switch_off(cx, "cp-alice");
    refresh(cx, &dashboard);
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "the organization's note doesn't outlive its record"
    );
}

// #353: a refresh request that changes no setting writes no snapshots, and switching a record off, which drops a row,
// writes them once.
#[gpui_kit::test]
fn a_settings_change_writes_the_snapshots_once_at_most(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-seatless-saves-once",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let seatless: Arc<dyn UsageProvider> = Arc::new(SeatlessAlice);
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |_: &SettingsHub| vec![seatless.clone()]);
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let writes = |cx: &mut TestAppContext| dashboard.read_with(cx, |dashboard, _| dashboard.snapshot_writes());
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    let before = writes(cx);
    cx.update(SettingsHub::request_refresh);
    assert_eq!(writes(cx), before, "a refresh request alone saves nothing");
    cx.run_until_parked();
    let before = writes(cx);
    switch_off(cx, "cp-alice");
    assert!(!ids(cx, &dashboard).contains(&alice), "her seatless row goes");
    assert_eq!(writes(cx), before + 1, "the change that dropped it writes once");
}

// SFL round 1 on #356: snapshots restored just as saved aren't written again by a refresh request before the first
// fetch has landed.
#[gpui_kit::test]
fn a_refresh_request_before_the_first_fetch_doesn_t_rewrite_the_restored_snapshots(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-restore-unchanged", "{}");
    let saved = AccountSnapshot::new(
        AccountId::new("claude-1"),
        Provider::Claude,
        Vec::new(),
        chrono::Utc::now(),
    );
    codexbar_store::snapshots::save_copilot_snapshots(&settings.0, &[saved], &[], &[]).unwrap();
    let claude = FakeProvider::new(Provider::Claude, "claude-1", Some(0.4));
    let dashboard = open_live(cx, &settings, vec![claude]);
    assert_eq!(state(cx, &dashboard, "claude-1"), AccountState::Restored);
    cx.update(SettingsHub::request_refresh);
    assert_eq!(
        dashboard.read_with(cx, |dashboard, _| dashboard.snapshot_writes()),
        0,
        "nothing new to write"
    );
    cx.run_until_parked();
    assert!(
        dashboard.read_with(cx, |dashboard, _| dashboard.snapshot_writes()) >= 1,
        "the fetch's usage is written"
    );
}

// #358: history adds a trend to a restored row, which isn't saved, so snapshots restored just as saved still aren't
// written again before the first fetch.
#[gpui_kit::test]
fn restored_snapshots_history_adds_a_trend_to_aren_t_rewritten_before_the_first_fetch(cx: &mut TestAppContext) {
    use codexbar_store::summary::Point;
    let settings = TempSettings::new("lifecycle-restore-enriched", "{}");
    let now = chrono::Utc::now();
    let weekly = Metric::Window {
        label: "Weekly".into(),
        used: 0.4,
        resets_at: fake_resets_at(),
        pace: None,
        length: None,
    };
    let key = weekly.key();
    let saved = AccountSnapshot::new(AccountId::new("claude-1"), Provider::Claude, vec![weekly], now);
    codexbar_store::snapshots::save_copilot_snapshots(&settings.0, &[saved], &[], &[]).unwrap();
    let mut history = codexbar_store::HistoryStore::in_memory(chrono::Duration::days(30));
    history.insert_points(
        "claude-1",
        &key,
        &[
            Point::new(now - chrono::Duration::days(2), 0.2),
            Point::new(now - chrono::Duration::days(1), 0.3),
        ],
    );
    let claude: Arc<dyn UsageProvider> = FakeProvider::new(Provider::Claude, "claude-1", Some(0.4));
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |_: &SettingsHub| vec![claude.clone()]);
    let dashboard = open_live_history(cx, &settings, factory, MemoryCredentialStore::default(), history);
    assert_eq!(state(cx, &dashboard, "claude-1"), AccountState::Restored);
    let trend = cx.update(|cx| {
        dashboard
            .read(cx)
            .account("claude-1")
            .map(|account| account.trend().len())
    });
    assert!(trend.is_some_and(|len| len >= 2), "history adds a trend: {trend:?}");
    cx.update(SettingsHub::request_refresh);
    assert_eq!(
        dashboard.read_with(cx, |dashboard, _| dashboard.snapshot_writes()),
        0,
        "the trend isn't saved, so there is nothing new to write"
    );
}

// SFL round 2 on #356: snapshots saved before #350 don't say how each Copilot row was read. They are never taken as
// written, so the next save, here a refresh request before the first fetch, records it.
#[gpui_kit::test]
fn snapshots_saved_without_how_copilot_read_them_are_written_again(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-restore-legacy", "{}");
    let saved = AccountSnapshot::new(
        AccountId::new("claude-1"),
        Provider::Claude,
        Vec::new(),
        chrono::Utc::now(),
    );
    codexbar_store::snapshots::save_snapshots(&settings.0, &[saved]).unwrap();
    assert_eq!(codexbar_store::snapshots::load_discovered(&settings.0), None);
    let claude = FakeProvider::new(Provider::Claude, "claude-1", Some(0.4));
    let dashboard = open_live(cx, &settings, vec![claude]);
    assert_eq!(state(cx, &dashboard, "claude-1"), AccountState::Restored);
    cx.update(SettingsHub::request_refresh);
    assert_eq!(
        dashboard.read_with(cx, |dashboard, _| dashboard.snapshot_writes()),
        1,
        "the legacy file is written with how its rows were read"
    );
    assert_eq!(
        codexbar_store::snapshots::load_discovered(&settings.0),
        Some(Vec::new())
    );
}

// #353: Copilot groups an organization's billing in any capitalization. Alice's seatless row shows acme's credits;
// her record recapitalized to Acme still bills that organization, so the row stays through rate-limited refreshes.
#[gpui_kit::test]
fn a_seatless_row_stays_when_its_organization_is_only_recapitalized(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-seatless-recapitalized",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" } ] }"#,
    );
    let seatless: Arc<dyn UsageProvider> =
        SeatlessNoted::new("No Copilot seat on this account. It shows acme's AI credits.", true);
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |_: &SettingsHub| vec![seatless.clone()]);
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    assert!(alice_notes(cx, &dashboard, "acme's AI credits"));
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let record = settings
                .accounts()
                .iter()
                .find(|a| a.id == "cp-alice")
                .cloned()
                .unwrap();
            settings.upsert(codexbar_store::settings::AccountRecord {
                copilot_organization: Some("Acme".into()),
                ..record
            })
        })
    })
    .unwrap();
    cx.run_until_parked();
    refresh(cx, &dashboard);
    assert!(
        alice_notes(cx, &dashboard, "acme's AI credits"),
        "the recapitalized record still bills the organization the row names"
    );
}

/// Copilot reading Alice with usage of her own and, when `note` is set, the note an enterprise's billing adds.
struct AliceNoted {
    note: Option<&'static str>,
}

impl UsageProvider for AliceNoted {
    fn name(&self) -> &'static str {
        Provider::Copilot.display_name()
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for outcomes")
    }

    fn fetch_outcomes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        let alice = AccountSnapshot::new(
            codexbar_providers::copilot::account_id("alice"),
            Provider::Copilot,
            vec![codexbar_core::Metric::Activity {
                label: "Premium requests".into(),
                count: 3,
            }],
            now,
        )
        .with_label("alice");
        Ok(vec![codexbar_providers::AccountOutcome::Fresh(match self.note {
            Some(note) => alice.with_message(note),
            None => alice,
        })])
    }
}

/// `AliceNoted` once, then GitHub rate-limiting Copilot: counts the fetches themselves, not the factory's calls, which
/// also list the configured adapters.
struct NotedOnce {
    fetches: std::sync::atomic::AtomicUsize,
    first: AliceNoted,
}

impl UsageProvider for NotedOnce {
    fn name(&self) -> &'static str {
        Provider::Copilot.display_name()
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for outcomes")
    }

    fn fetch_outcomes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        if self.fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            self.first.fetch_outcomes(now)
        } else {
            Err(ProviderError::Http { status: 429 })
        }
    }
}

/// Whether Alice's shown row carries a note mentioning `text`.
fn alice_notes(cx: &mut TestAppContext, dashboard: &Entity<Dashboard>, text: &str) -> bool {
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    cx.update(|cx| {
        dashboard
            .read(cx)
            .account(&alice)
            .is_some_and(|row| row.messages().iter().any(|message| message.contains(text)))
    })
}

// SFL round 1 on #351: Alice kept for discovery after her record was switched off is no longer kept once that record
// is switched on again, here with an enterprise's billing. An unrelated change while its fetch runs doesn't swap her
// billed row for the older one, and a rate-limited refresh after keeps the billed row.
#[gpui_kit::test]
fn a_user_switched_on_again_keeps_their_billed_row_past_an_unrelated_change(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-kept-user-back-on",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let billed = Arc::new(NotedOnce {
        fetches: std::sync::atomic::AtomicUsize::new(0),
        first: AliceNoted {
            note: Some("Shows Acme's AI credits."),
        },
    });
    let billed_fetches = billed.clone();
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let record = hub
            .settings()
            .accounts()
            .iter()
            .find(|record| record.id == "cp-alice")
            .cloned()
            .unwrap();
        let limited = || {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        };
        vec![match (record.enabled, record.copilot_enterprise.is_some()) {
            (false, _) => limited(),
            (true, false) => users.clone(),
            // Her first billed fetch, then GitHub rate-limits Copilot.
            (true, true) => billed.clone() as Arc<dyn UsageProvider>,
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    assert!(ids(cx, &dashboard).contains(&alice), "kept for discovery");
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let mut record = settings
                .accounts()
                .iter()
                .find(|a| a.id == "cp-alice")
                .cloned()
                .unwrap();
            record.enabled = true;
            record.copilot_organization = Some("acme".into());
            record.copilot_enterprise = Some("acme-ent".into());
            settings.upsert(record)
        })
    })
    .unwrap();
    // An unrelated change while that fetch runs.
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let mut record = settings.accounts().iter().find(|a| a.id == "cp-cli").cloned().unwrap();
            record.label = "Every GitHub CLI user".into();
            settings.upsert(record)
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        alice_notes(cx, &dashboard, "Acme"),
        "her billed row stays through the rate-limited refresh"
    );
    assert_eq!(billed_fetches.fetches.load(std::sync::atomic::Ordering::SeqCst), 2);
}

// SFL round 1 on #351: Alice has no seat, and one of her two records bills an organization on its own, which fills her
// row with its credits. Switching that record off takes the row away though the other record still names her: her next
// fetch reports the missing seat, and would otherwise keep the old row with the organization's note.
#[gpui_kit::test]
fn switching_off_a_seatless_user_s_billing_record_drops_its_note_beside_another_record(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-seatless-two-records",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" },
            { "id": "cp-alice-2", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" } ] }"#,
    );
    let seatless: Arc<dyn UsageProvider> = Arc::new(SeatlessAlice);
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let billing_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if billing_on {
            seatless.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    assert!(alice_notes(cx, &dashboard, "acme's AI credits"));
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    assert!(
        !alice_notes(cx, &dashboard, "acme's AI credits"),
        "the organization's note doesn't outlive its record"
    );
}

// SFL round 1 on #351: a row saved by an older build, which doesn't say how it was read, while Alice's CodexBar sign-in
// is on but has no token: it may have had one when the row was saved. Switching that sign-in off takes the row away,
// though discovery is on.
#[gpui_kit::test]
fn an_older_build_s_row_a_signed_out_codexbar_sign_in_may_have_read_goes_with_it(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-legacy-signed-out-oauth",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let saved = AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now());
    codexbar_store::snapshots::save_snapshots(&settings.0, &[saved]).unwrap();
    let limited =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::Http { status: 429 });
    let dashboard = open_live_fixed(cx, &settings, vec![limited as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    let alice = alice.as_str().to_owned();
    assert!(
        ids(cx, &dashboard).contains(&alice),
        "restored, through a rate-limited start"
    );
    switch_off(cx, "cp-alice");
    assert!(
        !ids(cx, &dashboard).contains(&alice),
        "not one discovery is known to read"
    );
}

// SFL round 2 on #351: as `switching_off_a_seatless_user_s_billing_record_drops_its_note_beside_another_record`, with
// the billing record switched off while a refresh runs: that refresh's late result doesn't bring the note back.
#[gpui_kit::test]
fn a_refresh_from_before_a_seatless_user_s_billing_went_doesn_t_bring_its_note_back(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-seatless-in-flight",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" },
            { "id": "cp-alice-2", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" } ] }"#,
    );
    let seatless: Arc<dyn UsageProvider> = Arc::new(SeatlessAlice);
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let billing_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if billing_on {
            seatless.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    assert!(alice_notes(cx, &dashboard, "acme's AI credits"));
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    assert!(
        !alice_notes(cx, &dashboard, "acme's AI credits"),
        "the late result doesn't bring the organization's note back"
    );
}

// SFL round 2 on #351: Alice is billed for two organizations on their own, and her seatless row shows both. Switching
// one of those records off takes the row away, though the other still bills her: its note names the switched-off one.
#[gpui_kit::test]
fn switching_off_one_of_a_seatless_user_s_organizations_drops_its_note(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-seatless-two-orgs",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" },
            { "id": "cp-alice-globex", "providerId": "Copilot", "displayLabel": "Alice (Globex)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "globex" } ] }"#,
    );
    let seatless: Arc<dyn UsageProvider> = SeatlessNoted::new(
        "No Copilot seat on this account. It shows acme and globex's AI credits.",
        false,
    );
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let both_on = hub.settings().accounts().iter().all(|record| record.enabled);
        vec![if both_on {
            seatless.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    assert!(alice_notes(cx, &dashboard, "AI credits"));
    switch_off(cx, "cp-alice-globex");
    cx.run_until_parked();
    assert!(
        !alice_notes(cx, &dashboard, "AI credits"),
        "the note naming the switched-off organization goes"
    );
}

// SFL round 2 on #351: a Copilot row saved as not read the way discovery reads it (a CodexBar sign-in read it), whose
// record is gone by the next start, isn't restored: only discovery could show it, and it doesn't read it that way.
#[gpui_kit::test]
fn a_saved_row_no_record_or_discovery_reads_isn_t_restored(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-restored-unread",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let bob = codexbar_providers::copilot::account_id("bob");
    let saved = [
        AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now()),
        AccountSnapshot::new(bob.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now()),
    ];
    codexbar_store::snapshots::save_discovered_snapshots(&settings.0, &saved, &[bob.as_str().to_owned()]).unwrap();
    let signed_out =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::NotSignedIn {
            hint: "Sign in to the GitHub CLI.",
        });
    let dashboard = open_live_fixed(cx, &settings, vec![signed_out as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    let shown = ids(cx, &dashboard);
    assert!(
        !shown.contains(&alice.as_str().to_owned()),
        "the removed sign-in's row isn't restored"
    );
    assert!(shown.contains(&bob.as_str().to_owned()), "the row discovery read is");
}

/// Copilot reading Alice without a seat, her row saying `note`; with `once`, GitHub rate-limits Copilot after the first
/// fetch.
struct SeatlessNoted {
    note: &'static str,
    once: bool,
    fetches: std::sync::atomic::AtomicUsize,
}

impl SeatlessNoted {
    fn new(note: &'static str, once: bool) -> Arc<Self> {
        Arc::new(Self {
            note,
            once,
            fetches: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

impl UsageProvider for SeatlessNoted {
    fn name(&self) -> &'static str {
        Provider::Copilot.display_name()
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for outcomes")
    }

    fn fetch_outcomes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        if self.once && self.fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
            return Err(ProviderError::Http { status: 429 });
        }
        Ok(vec![codexbar_providers::AccountOutcome::Fresh(
            AccountSnapshot::new(
                codexbar_providers::copilot::account_id("alice"),
                Provider::Copilot,
                Vec::new(),
                now,
            )
            .with_label("alice")
            .with_message(self.note),
        )])
    }
}

// SFL round 3 on #351: Alice's seatless row shows Acme's credits. A second organization's billing record added for her
// and switched off again before any fetch shows it leaves that row: it names only Acme, still billed, so it stays
// through the rate-limited refreshes.
#[gpui_kit::test]
fn a_seatless_row_stays_when_another_organization_s_billing_comes_and_goes(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-seatless-org-added-and-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" } ] }"#,
    );
    let seatless: Arc<dyn UsageProvider> =
        SeatlessNoted::new("No Copilot seat on this account. It shows acme's AI credits.", true);
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |_: &SettingsHub| vec![seatless.clone()]);
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    assert!(alice_notes(cx, &dashboard, "acme's AI credits"));
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            let mut record = settings
                .accounts()
                .iter()
                .find(|a| a.id == "cp-alice")
                .cloned()
                .unwrap();
            record.id = "cp-alice-globex".into();
            record.label = "Alice (Globex)".into();
            record.copilot_organization = Some("globex".into());
            settings.upsert(record)
        })
    })
    .unwrap();
    switch_off(cx, "cp-alice-globex");
    cx.run_until_parked();
    assert!(
        alice_notes(cx, &dashboard, "acme's AI credits"),
        "the row naming only Acme stays"
    );
}

// SFL round 3 on #351: Alice's seatless row, saved while a record billed Acme on its own, isn't restored once that
// record is switched off before the next start, though another record still names her: its note names that billing.
#[gpui_kit::test]
fn a_saved_seatless_row_isn_t_restored_once_its_billing_is_off(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-restored-seatless-billing-off",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice (Acme)", "enabled": false,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice", "copilotOrganization": "acme" },
            { "id": "cp-alice-2", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let saved = AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now())
        .with_message("No Copilot seat on this account. It shows acme's AI credits.");
    codexbar_store::snapshots::save_discovered_snapshots(&settings.0, &[saved], &[]).unwrap();
    let limited =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::Http { status: 429 });
    let dashboard = open_live_fixed(cx, &settings, vec![limited as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    assert!(
        !alice_notes(cx, &dashboard, "acme's AI credits"),
        "the switched-off billing's note isn't restored"
    );
}

/// Copilot's adapter, `inner`, built to fetch Alice with her CodexBar sign-in (`own_sign_ins`).
struct SignedInAs {
    inner: Arc<dyn UsageProvider>,
}

impl SignedInAs {
    fn alice(inner: Arc<dyn UsageProvider>) -> Arc<dyn UsageProvider> {
        Arc::new(Self { inner })
    }
}

impl UsageProvider for SignedInAs {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn fetch(&self, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        self.inner.fetch(now)
    }

    fn fetch_outcomes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        self.inner.fetch_outcomes(now)
    }

    fn own_sign_ins(&self) -> Vec<String> {
        vec![codexbar_providers::copilot::account_id("alice").as_str().to_owned()]
    }
}

/// Alice on a CodexBar sign-in (`cp-alice`, its token saved when `token`) with a discovery record; Copilot's adapter
/// fetches her with that sign-in when `adapter_signed_in`. Then her sign-in is switched off and GitHub rate-limits
/// Copilot: whether her row is still shown.
fn alice_kept_after_sign_in_off(cx: &mut TestAppContext, name: &str, token: bool, adapter_signed_in: bool) -> bool {
    let settings = TempSettings::new(
        name,
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![match (alice_on, adapter_signed_in) {
            (true, true) => SignedInAs::alice(users.clone()),
            (true, false) => users.clone(),
            (false, _) => FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>,
        }]
    });
    let store = MemoryCredentialStore::default();
    if token {
        codexbar_store::credentials::write_long(&store, "cp-alice", "gho_alice").unwrap();
    }
    let dashboard = open_live_factory(cx, &settings, factory, store);
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    assert!(ids(cx, &dashboard).contains(&alice));
    switch_off(cx, "cp-alice");
    cx.run_until_parked();
    ids(cx, &dashboard).contains(&alice)
}

// SFL rounds 4 and 5 on #351: how a refresh read Alice is what its adapter was built to fetch her with, not what the
// credential store says before or after. Built with her CodexBar sign-in, her row goes with it, though the token was
// removed by the time the dashboard could have looked.
#[gpui_kit::test]
fn a_row_the_adapter_fetched_with_codexbar_s_sign_in_goes_with_it(cx: &mut TestAppContext) {
    let kept = alice_kept_after_sign_in_off(cx, "copilot-adapter-signed-in", false, true);
    assert!(!kept, "the sign-in's usage doesn't stay for discovery");
}

// SFL round 5 on #351: and an adapter that reads Alice through the GitHub CLI, her token gone before it was built,
// leaves a row discovery reads the same way, which stays for discovery though the token is saved again.
#[gpui_kit::test]
fn a_row_the_adapter_read_through_the_github_cli_stays_for_discovery(cx: &mut TestAppContext) {
    let kept = alice_kept_after_sign_in_off(cx, "copilot-adapter-through-cli", true, false);
    assert!(kept, "discovery reads the same row for her");
}

// SFL round 4 on #351: Alice stayed for discovery after her record was switched off, and a rate-limited refresh hasn't
// read her again; that is saved with her row.
#[gpui_kit::test]
fn a_kept_user_is_saved_as_kept(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-kept-saved",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let users: Arc<dyn UsageProvider> = Arc::new(CopilotUsers { alice_fails: false });
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        let alice_on = hub
            .settings()
            .accounts()
            .iter()
            .any(|record| record.id == "cp-alice" && record.enabled);
        vec![if alice_on {
            users.clone()
        } else {
            FakeProvider::new(Provider::Copilot, "copilot-alice", None)
                .failing_with(ProviderError::Http { status: 429 }) as Arc<dyn UsageProvider>
        }]
    });
    let dashboard = open_live_factory(cx, &settings, factory, MemoryCredentialStore::default());
    cx.run_until_parked();
    let alice = codexbar_providers::copilot::account_id("alice").as_str().to_owned();
    switch_off(cx, "cp-alice");
    // Saved with the change itself, before its refresh lands: quitting then keeps it (SFL round 5 on #351).
    assert_eq!(
        codexbar_store::snapshots::load_kept(&settings.0),
        std::slice::from_ref(&alice)
    );
    cx.run_until_parked();
    assert!(ids(cx, &dashboard).contains(&alice), "kept for discovery");
    assert_eq!(codexbar_store::snapshots::load_kept(&settings.0), [alice]);
}

// SFL round 4 on #351: a row saved as kept for discovery is still kept after a restart, so it goes when the startup
// refresh finds the GitHub CLI signed in to no one.
#[gpui_kit::test]
fn a_row_saved_as_kept_goes_when_the_github_cli_reads_no_one_after_a_restart(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-kept-across-restart",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": false,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" },
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let alice = codexbar_providers::copilot::account_id("alice");
    let saved = AccountSnapshot::new(alice.clone(), Provider::Copilot, Vec::new(), chrono::Utc::now());
    let ids_saved = [alice.as_str().to_owned()];
    codexbar_store::snapshots::save_copilot_snapshots(&settings.0, &[saved], &ids_saved, &ids_saved).unwrap();
    let signed_out =
        FakeProvider::new(Provider::Copilot, "copilot-alice", None).failing_with(ProviderError::NotSignedIn {
            hint: "Sign in to the GitHub CLI.",
        });
    let dashboard = open_live_fixed(cx, &settings, vec![signed_out as Arc<dyn UsageProvider>]);
    cx.run_until_parked();
    assert!(
        !ids(cx, &dashboard).contains(&alice.as_str().to_owned()),
        "no one signed in, so no one discovered"
    );
}

/// Greptile's adapter for its record `account`, whose account failed: its failure row carries that account's id.
struct FailsFor {
    account: &'static str,
}

impl UsageProvider for FailsFor {
    fn name(&self) -> &'static str {
        Provider::Greptile.display_name()
    }

    fn account_id(&self) -> Option<&str> {
        Some(self.account)
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for outcomes")
    }

    fn fetch_outcomes(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        Ok(vec![codexbar_providers::AccountOutcome::Failed {
            account: codexbar_core::AccountId::new(self.account),
            label: Some("team".into()),
            error: ProviderError::Http { status: 503 },
        }])
    }
}

// SFL round 6 on #344 (#346): switching Alice's Copilot sign-in off drops only Copilot's rows for her and her
// organization card. Greptile rows a settings file gave the same ids, a usage row and a failure row, stay.
#[gpui_kit::test]
fn a_switched_off_copilot_user_leaves_another_provider_s_rows_with_their_ids(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "copilot-off-other-provider-ids",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-alice", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "alice", "copilotOrganization": "acme" },
            { "id": "copilot-alice", "providerId": "Greptile", "displayLabel": "Acme", "enabled": true,
              "authenticationMethod": "ApiKey" },
            { "id": "copilotorg-acme", "providerId": "Greptile", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let org = codexbar_providers::copilot::org_account_id("acme").as_str().to_owned();
    assert_eq!(org, "copilotorg-acme", "the id Alice's organization card has");
    let providers: Vec<Arc<dyn UsageProvider>> = vec![
        FakeProvider::for_account(Provider::Greptile, "copilot-alice", Some(0.3)) as Arc<dyn UsageProvider>,
        Arc::new(FailsFor {
            account: "copilotorg-acme",
        }),
    ];
    let dashboard = open_live_fixed(cx, &settings, providers);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    let shown = |cx: &mut TestAppContext| {
        let ids = ids(cx, &dashboard);
        (ids.contains(&"copilot-alice".to_owned()), ids.contains(&org))
    };
    assert_eq!(shown(cx), (true, true));
    assert!(visible(cx, handle, "retry-Greptile-copilotorg-acme"));
    switch_off(cx, "cp-alice");
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(shown(cx), (true, true), "Greptile's rows stay");
    assert!(
        visible(cx, handle, "retry-Greptile-copilotorg-acme"),
        "and its failure row"
    );
}

// SFL on #344: a Copilot user switched off while a refresh runs doesn't come back with its results, nor does their
// usage row stay.
#[gpui_kit::test]
fn a_copilot_user_switched_off_during_a_refresh_stays_gone(cx: &mut TestAppContext) {
    let (dashboard, handle, _settings) = bob_fails_beside_alice(
        cx,
        "failure-copilot-bob-in-flight",
        r#", "externalAccountId": "bob""#,
        false,
    );
    let bob = codexbar_providers::copilot::account_id("bob");
    assert!(ids(cx, &dashboard).contains(&bob.as_str().to_owned()));
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    switch_bob(cx, false);
    assert!(!ids(cx, &dashboard).contains(&bob.as_str().to_owned()), "gone at once");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        !ids(cx, &dashboard).contains(&bob.as_str().to_owned()),
        "the running refresh doesn't bring the row back"
    );
    assert!(!visible(cx, handle, "retry-Copilot-bob"), "nor its failure");
    assert!(
        ids(cx, &dashboard).contains(&codexbar_providers::copilot::account_id("alice").as_str().to_owned()),
        "Alice stays"
    );
}

// Codex on #342: Codex on with no account configured runs on its implicit record, which isn't in the settings file;
// its row keeps the Codex CLI's sign-in.
#[gpui_kit::test]
fn the_implicit_codex_account_keeps_its_cli_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-codex-implicit",
        r#"{ "accountConfigurationVersion": 1, "accounts": [] }"#,
    );
    let implicit: &'static str = Box::leak(
        SettingsHub::implicit_account(codexbar_store::settings::names::CODEX)
            .id
            .into_boxed_str(),
    );
    let codex =
        FakeProvider::for_record(Provider::Codex, "codex-identity", implicit).failing_with(ProviderError::Expired {
            hint: "Sign in to the Codex CLI with ChatGPT.",
        });
    let _dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        visible(cx, handle, "cli-sign-in-ChatGPT · Codex-codex-identity"),
        "the Codex CLI's sign-in"
    );
}

// SFL on #342: an adapter's record id is looked up among its own provider's records only.
#[gpui_kit::test]
fn an_adapter_s_record_id_never_resolves_to_another_provider_s_record(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-record-other-provider",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "shared-id", "providerId": "OpenRouter", "displayLabel": "Key", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let codex = FakeProvider::for_record(Provider::Codex, "codex-implicit", "shared-id").failing_with(
        ProviderError::NotSignedIn {
            hint: "Sign in to the Codex CLI with ChatGPT.",
        },
    );
    let dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();
    let target = cx.update(|cx| {
        dashboard
            .read(cx)
            .settings_target_record("ChatGPT · Codex", Some("codex-implicit".into()), cx)
    });
    assert_ne!(target.as_deref(), Some("shared-id"), "not the OpenRouter record");
}

#[gpui_kit::test]
fn an_organization_card_one_user_bills_offers_that_user_s_sign_in(cx: &mut TestAppContext) {
    let (handle, _settings) = acme_fails(
        cx,
        "failure-copilot-org-one",
        r#"{ "id": "cp-bob", "providerId": "Copilot", "displayLabel": "Bob", "enabled": true,
             "authenticationMethod": "CommandLine", "externalAccountId": "bob", "copilotOrganization": "acme" }"#,
    );
    assert!(
        visible(cx, handle, "cli-sign-in-Copilot-acme"),
        "Bob's GitHub CLI sign-in"
    );
}

/// Copilot failing as a whole (no account reported), with only OAuth records: `ids` of them.
fn copilot_oauth_only(cx: &mut TestAppContext, name: &str, ids: &[&str]) -> (AnyWindowHandle, TempSettings) {
    let accounts: Vec<String> = ids
        .iter()
        .map(|id| {
            format!(
                r#"{{ "id": "{id}", "providerId": "Copilot", "displayLabel": "{id}", "enabled": true,
                  "authenticationMethod": "OAuth" }}"#
            )
        })
        .collect();
    let settings = TempSettings::new(
        name,
        &format!(
            r#"{{ "accountConfigurationVersion": 1, "accounts": [ {} ] }}"#,
            accounts.join(", ")
        ),
    );
    let copilot = FakeProvider::new(Provider::Copilot, "copilot", None)
        .failing_with(ProviderError::NotSignedIn { hint: "Sign in again." });
    let _dashboard = open_live(cx, &settings, vec![copilot]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (handle, settings)
}

// SFL on #340: with only CodexBar's sign-in in use, the GitHub CLI's sign-in would sign in something Copilot never
// reads. One OAuth record gets its own sign-in; several leave Open settings.
#[gpui_kit::test]
fn an_oauth_only_copilot_failure_offers_codexbar_s_sign_in(cx: &mut TestAppContext) {
    let (handle, _settings) = copilot_oauth_only(cx, "failure-copilot-oauth-only", &["cp-1"]);
    assert!(visible(cx, handle, "sign-in-Copilot"), "the one OAuth record's sign-in");
    assert!(!visible(cx, handle, "cli-sign-in-Copilot"));
}

#[gpui_kit::test]
fn several_oauth_records_failing_as_one_offer_no_guess(cx: &mut TestAppContext) {
    let (handle, _settings) = copilot_oauth_only(cx, "failure-copilot-oauth-two", &["cp-1", "cp-2"]);
    assert!(!visible(cx, handle, "sign-in-Copilot") && !visible(cx, handle, "cli-sign-in-Copilot"));
    assert!(visible(cx, handle, "fix-Copilot"), "Open settings stays");
}

/// Bob's row with an OAuth and a Command line record both owning his account, in that settings order reversed (the
/// Command line record first); `signed_in` gives the OAuth record a saved token.
fn bob_owned_twice(
    cx: &mut TestAppContext,
    name: &str,
    signed_in: bool,
) -> (Entity<Dashboard>, AnyWindowHandle, TempSettings) {
    let settings = TempSettings::new(
        name,
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-cli", "providerId": "Copilot", "displayLabel": "CLI", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "bob" },
            { "id": "cp-oauth", "providerId": "Copilot", "displayLabel": "OAuth", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "bob" } ] }"#,
    );
    let store = MemoryCredentialStore::default();
    if signed_in {
        codexbar_store::credentials::write_long(&store, "cp-oauth", "gho_test_token").unwrap();
    }
    let dashboard = open_live_dyn(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
        store,
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (dashboard, handle, settings)
}

// SFL on #340: Copilot reads CodexBar's own token for Bob when his OAuth record has one, so his row's failure is that
// record's, whichever record the ownership map lists first. SFL on #342: CodexBar's GitHub sign-in refuses a user
// another record already names, so the row offers no sign-in that would be refused; Open settings opens the OAuth
// record.
#[gpui_kit::test]
fn a_user_two_records_own_gets_no_sign_in_that_would_be_refused(cx: &mut TestAppContext) {
    let (dashboard, handle, _settings) = bob_owned_twice(cx, "failure-copilot-shared-identity", true);
    assert!(
        !visible(cx, handle, "sign-in-Copilot-bob"),
        "CodexBar's would be refused"
    );
    assert!(
        !visible(cx, handle, "cli-sign-in-Copilot-bob"),
        "the GitHub CLI's isn't what failed"
    );
    assert!(visible(cx, handle, "fix-Copilot-bob"), "Open settings stays");
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(target.as_deref(), Some("cp-oauth"));
}

// SFL on #340: with no token on the OAuth record, Copilot reads the GitHub CLI's for Bob, so a rejected one is the
// CLI's to fix.
#[gpui_kit::test]
fn a_user_whose_codexbar_sign_in_is_gone_gets_the_github_cli_s(cx: &mut TestAppContext) {
    let (dashboard, handle, _settings) = bob_owned_twice(cx, "failure-copilot-shared-signed-out", false);
    assert!(
        visible(cx, handle, "cli-sign-in-Copilot-bob"),
        "the GitHub CLI's sign-in"
    );
    assert!(!visible(cx, handle, "sign-in-Copilot-bob"));
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(target.as_deref(), Some("cp-cli"));
}

// SFL on #340: a Cursor app account reported under its token's identity (owned by no record) beside an OAuth record
// keeps its switch: help goes by the Cursor app record, not the OAuth record the target fell back to.
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn a_cursor_app_account_reported_by_its_identity_keeps_its_switch(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-cursor-identity",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cu-oauth", "providerId": "Cursor", "displayLabel": "OAuth", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "user_oauth" },
            { "id": "cu-app", "providerId": "Cursor", "displayLabel": "App", "enabled": true,
              "authenticationMethod": "Automatic" } ] }"#,
    );
    let cursor =
        FakeProvider::for_account(Provider::Cursor, "user_app", None).failing_with(ProviderError::NotSignedIn {
            hint: "Sign in to Cursor, then refresh CodexBar.",
        });
    let dashboard = open_live(cx, &settings, vec![cursor]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        visible(cx, handle, "switch-sign-in-Cursor-user_app"),
        "the app account's switch"
    );
    assert!(
        !visible(cx, handle, "sign-in-Cursor-user_app"),
        "not the OAuth record's sign-in"
    );
    // Codex on #340: the switch moves the app account, not the OAuth record Settings would open first.
    let target = cx.update(|cx| {
        dashboard
            .read(cx)
            .switch_target_record("Cursor", Some("user_app".to_owned()), cx)
    });
    assert_eq!(target.as_deref(), Some("cu-app"));
    click(cx, handle, "switch-sign-in-Cursor-user_app");
    assert_eq!(cx.update(|cx| dashboard.read(cx).view()), DashboardView::Settings);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "account-save"), "the app account's dialog");
}

// SFL round 6 on #340: a Copilot record whose custom id equals Bob's dashboard account (but that owns Alice's) never
// takes Bob's failure.
#[gpui_kit::test]
fn a_record_whose_id_equals_a_user_s_account_never_takes_its_failure(cx: &mut TestAppContext) {
    let bob = codexbar_providers::copilot::account_id("bob");
    let settings = TempSettings::new(
        "failure-copilot-custom-id",
        &format!(
            r#"{{ "accountConfigurationVersion": 1, "accounts": [
                {{ "id": "{bob}", "providerId": "Copilot", "displayLabel": "Alice", "enabled": true,
                  "authenticationMethod": "OAuth", "externalAccountId": "alice" }},
                {{ "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
                  "authenticationMethod": "CommandLine" }} ] }}"#,
            bob = bob.as_str()
        ),
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(target.as_deref(), Some("cp-cli"), "not Alice's record, whatever its id");
}

// SFL on #340: another provider's record whose id happens to equal Bob's Copilot account never takes his failure.
#[gpui_kit::test]
fn another_provider_s_record_never_takes_a_copilot_failure(cx: &mut TestAppContext) {
    let bob = codexbar_providers::copilot::account_id("bob");
    let settings = TempSettings::new(
        "failure-copilot-foreign-id",
        &format!(
            r#"{{ "accountConfigurationVersion": 1, "accounts": [
                {{ "id": "{bob}", "providerId": "OpenRouter", "displayLabel": "Same id", "enabled": true,
                  "authenticationMethod": "ApiKey" }},
                {{ "id": "cp-cli", "providerId": "Copilot", "displayLabel": "All", "enabled": true,
                  "authenticationMethod": "CommandLine" }} ] }}"#,
            bob = bob.as_str()
        ),
    );
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(CopilotUsers { alice_fails: false }) as Arc<dyn UsageProvider>],
    );
    cx.run_until_parked();
    let target = cx.update(|cx| dashboard.read(cx).settings_target_record("Copilot", None, cx));
    assert_eq!(
        target.as_deref(),
        Some("cp-cli"),
        "the Copilot record, not the OpenRouter one"
    );
}
// SFL on #340: the implicit OpenCode cookie adapter failing beside the one OAuth record (whose own adapter would name
// it) gets no OAuth sign-in.
#[gpui_kit::test]
fn an_implicit_opencode_cookie_failure_never_starts_the_oauth_record_s_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "failure-opencode-implicit-cookie",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-oauth", "providerId": "OpenCodeGo", "displayLabel": "Console", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let cookie = FakeProvider::new(Provider::OpenCode, "opencode", None).failing_with(ProviderError::Expired {
        hint: "Update the dashboard auth cookie.",
    });
    let _dashboard = open_live(cx, &settings, vec![cookie]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "fix-OpenCode Go + Zen"), "Open settings stays");
    assert!(!visible(cx, handle, "sign-in-OpenCode Go + Zen"));
}

#[gpui_kit::test]
fn a_network_failure_offers_no_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new("failure-network-no-sign-in", "{}");
    let copilot = FakeProvider::new(Provider::Copilot, "copilot-1", None);
    let _dashboard = open_live(cx, &settings, vec![copilot]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "retry-Copilot"));
    assert!(!visible(cx, handle, "cli-sign-in-Copilot") && !visible(cx, handle, "sign-in-Copilot"));
}

#[gpui_kit::test]
fn a_forbidden_response_offers_only_retry(cx: &mut TestAppContext) {
    // Claude answers 403 for an organization policy; no key in Settings fixes that.
    let settings = TempSettings::new("failure-open-settings-forbidden", "{}");
    let refused =
        FakeProvider::new(Provider::Claude, "claude-1", None).failing_with(ProviderError::Http { status: 403 });
    let _dashboard = open_live(cx, &settings, vec![refused]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "retry-Claude"));
    assert!(!visible(cx, handle, "fix-Claude"));
}

#[gpui_kit::test]
fn a_network_failure_offers_only_retry(cx: &mut TestAppContext) {
    let settings = TempSettings::new("failure-open-settings-network", "{}");
    let offline = FakeProvider::new(Provider::Claude, "claude-1", None);
    let _dashboard = open_live(cx, &settings, vec![offline]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "retry-Claude"));
    assert!(
        !visible(cx, handle, "fix-Claude"),
        "nothing in Settings fixes a network error"
    );
}

// Both standard windows side by side (#195) when the table is wide enough; one metric per row otherwise.

#[gpui_kit::test]
fn a_wide_table_shows_the_five_hour_and_weekly_windows_side_by_side(cx: &mut TestAppContext) {
    let settings = TempSettings::new("wide-windows", "{}");
    let now = chrono::Utc::now();
    let window = |label: &str, used: f64| Metric::Window {
        label: label.into(),
        used,
        resets_at: now + chrono::Duration::hours(3),
        pace: None,
        length: None,
    };
    let both = AccountSnapshot::new(
        AccountId::new("codex-1"),
        Provider::Codex,
        vec![window("5-hour window", 0.91), window("Weekly", 0.47)],
        now,
    );
    let weekly_only = AccountSnapshot::new(
        AccountId::new("grok-1"),
        Provider::Grok,
        vec![window("Weekly usage", 0.27)],
        now,
    );
    let quota = AccountSnapshot::new(
        AccountId::new("copilot-1"),
        Provider::Copilot,
        vec![Metric::Quota {
            label: "Premium requests".into(),
            used: 1284,
            limit: 1500,
            resets_at: now + chrono::Duration::days(12),
            pace: None,
            length: None,
        }],
        now,
    );
    let provider: Arc<dyn UsageProvider> = Arc::new(FixedProvider(vec![both, weekly_only, quota]));
    let _dashboard = open_live_fixed(cx, &settings, vec![provider]);
    cx.run_until_parked();
    let handle = cx.windows()[0];

    // At the default 1440 width there is no room: the single-metric columns, as before.
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(label(cx, handle, "window-5h-codex-1"), None, "no window columns");
    assert_eq!(
        label(cx, handle, "progress-cell-codex-1").as_deref(),
        Some("91% used"),
        "the primary metric keeps its bar"
    );

    cx.simulate_window_resize(handle, size(px(2700.), px(1000.)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(
        label(cx, handle, "window-5h-codex-1").as_deref(),
        Some("5-hour window: 91%")
    );
    assert_eq!(label(cx, handle, "window-5h-codex-1-bar").as_deref(), Some("91% used"));
    assert_eq!(
        label(cx, handle, "window-weekly-codex-1").as_deref(),
        Some("Weekly: 47%")
    );
    assert_eq!(
        label(cx, handle, "window-weekly-codex-1-bar").as_deref(),
        Some("47% used")
    );
    // Its windows sit in their own columns, so the primary pair is blank, not a second copy.
    assert_eq!(
        label(cx, handle, "percent-codex-1").as_deref(),
        Some("Primary metric: not applicable")
    );
    assert_eq!(
        label(cx, handle, "progress-cell-codex-1").as_deref(),
        Some("Primary metric: not applicable")
    );
    // A weekly-only account leaves the 5-hour cells blank; a quota account leaves both pairs blank and keeps its
    // own bar.
    assert_eq!(
        label(cx, handle, "window-5h-grok-1").as_deref(),
        Some("5-hour: not applicable")
    );
    assert_eq!(
        label(cx, handle, "window-weekly-grok-1").as_deref(),
        Some("Weekly usage: 27%")
    );
    assert_eq!(
        label(cx, handle, "window-5h-copilot-1").as_deref(),
        Some("5-hour: not applicable")
    );
    assert_eq!(
        label(cx, handle, "window-weekly-copilot-1-bar").as_deref(),
        Some("Weekly: not applicable")
    );
    assert_eq!(
        label(cx, handle, "percent-copilot-1").as_deref(),
        Some("Premium requests: 86%")
    );
    assert_eq!(
        label(cx, handle, "progress-cell-copilot-1").as_deref(),
        Some("86% used")
    );

    // Narrow again: back to one metric per row.
    cx.simulate_window_resize(handle, size(px(1440.), px(960.)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(label(cx, handle, "window-weekly-codex-1"), None);
    assert_eq!(label(cx, handle, "progress-cell-codex-1").as_deref(), Some("91% used"));
}

/// Wide, each window shows its own reset beside its bar (#204), and the primary pair with its reset comes after
/// the windows (#207): blank for a window shown in its own columns, filled for a quota.
#[gpui_kit::test]
fn a_wide_table_shows_each_windows_own_reset(cx: &mut TestAppContext) {
    let settings = TempSettings::new("wide-resets", "{}");
    let now = chrono::Utc::now();
    let window = |label: &str, used: f64, resets_in: chrono::Duration| Metric::Window {
        label: label.into(),
        used,
        resets_at: now + resets_in,
        pace: None,
        length: None,
    };
    let codex = AccountSnapshot::new(
        AccountId::new("codex-1"),
        Provider::Codex,
        vec![
            window("5-hour window", 0.91, chrono::Duration::hours(3)),
            window("Weekly", 0.47, chrono::Duration::days(6)),
        ],
        now,
    );
    let grok = AccountSnapshot::new(
        AccountId::new("grok-1"),
        Provider::Grok,
        vec![window("Weekly usage", 0.27, chrono::Duration::days(2))],
        now,
    );
    let copilot = AccountSnapshot::new(
        AccountId::new("copilot-1"),
        Provider::Copilot,
        vec![Metric::Quota {
            label: "Premium requests".into(),
            used: 1284,
            limit: 1500,
            resets_at: now + chrono::Duration::days(12),
            pace: None,
            length: None,
        }],
        now,
    );
    let provider: Arc<dyn UsageProvider> = Arc::new(FixedProvider(vec![codex, grok, copilot]));
    let _dashboard = open_live_fixed(cx, &settings, vec![provider]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    let left = |hours: i64| codexbar_core::format::time_left_label(now + chrono::Duration::hours(hours), now);

    cx.simulate_window_resize(handle, size(px(2700.), px(1000.)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    // Each window's own reset, which differ.
    assert_eq!(
        label(cx, handle, "window-5h-codex-1-resets"),
        Some(format!("5-hour window resets: {}", left(3)))
    );
    assert_eq!(
        label(cx, handle, "window-weekly-codex-1-resets"),
        Some(format!("Weekly resets: {}", left(6 * 24)))
    );
    // The primary reset column is blank for a window that has its own columns.
    assert_eq!(
        label(cx, handle, "resets-codex-1").as_deref(),
        Some("Resets: not applicable")
    );
    // A weekly-only account: blank 5-hour reset, its own weekly reset.
    assert_eq!(
        label(cx, handle, "window-5h-grok-1-resets").as_deref(),
        Some("5-hour resets: not applicable")
    );
    assert_eq!(
        label(cx, handle, "window-weekly-grok-1-resets"),
        Some(format!("Weekly usage resets: {}", left(2 * 24)))
    );
    // A quota keeps its reset beside its own percentage and bar.
    assert_eq!(
        label(cx, handle, "window-weekly-copilot-1-resets").as_deref(),
        Some("Weekly resets: not applicable")
    );
    assert_eq!(
        label(cx, handle, "resets-copilot-1"),
        Some(format!("Resets: {}", left(12 * 24)))
    );

    // Narrow: the single reset column shows the primary metric's reset, as before.
    cx.simulate_window_resize(handle, size(px(1440.), px(960.)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(label(cx, handle, "window-5h-codex-1-resets"), None);
    assert_eq!(
        label(cx, handle, "resets-codex-1"),
        Some(format!("Resets: {}", left(3)))
    );
}

// Window placement (#194): saved once the window has rested, read back at the next start.

#[gpui_kit::test]
fn the_window_placement_is_saved_once_the_window_rests(cx: &mut TestAppContext) {
    let settings = TempSettings::new("placement-save", "{}");
    let _dashboard = open_live(cx, &settings, vec![]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.simulate_window_resize(handle, size(px(1200.), px(800.)));
    // The clock ticks once a second; a placement is saved once it stays the same for a tick.
    cx.executor().advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0)
        .window_placement()
        .cloned()
        .expect("the placement is in dashboard.json");
    assert_eq!((saved.width, saved.height), (1200., 800.));
    assert!(!saved.maximized && !saved.minimized);
    assert!(saved.display.is_some(), "the display is named");

    // A placement that stays the same isn't written again; a new one is.
    let written = std::fs::metadata(settings.0.join("dashboard.json"))
        .unwrap()
        .modified()
        .unwrap();
    cx.executor().advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    assert_eq!(
        std::fs::metadata(settings.0.join("dashboard.json"))
            .unwrap()
            .modified()
            .unwrap(),
        written
    );
    cx.simulate_window_resize(handle, size(px(1300.), px(900.)));
    cx.executor().advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0)
        .window_placement()
        .cloned()
        .unwrap();
    assert_eq!((saved.width, saved.height), (1300., 900.));
}

// #336: hiding the window to the tray changes nothing saved but the out-of-the-way flag. Windows keeps a hidden
// window's normal bounds and display, but a hidden or minimized window can't say whether it is also maximized, so the
// state seen while it was up is kept.
#[gpui_kit::test]
fn hiding_the_window_keeps_its_saved_display_bounds_and_maximized_state(cx: &mut TestAppContext) {
    let settings = TempSettings::new("placement-hidden", "{}");
    let dashboard = open_live(cx, &settings, vec![]);
    cx.run_until_parked();
    let shown = codexbar_store::prefs::WindowPlacement {
        display: Some("right".to_owned()),
        x: 2100.,
        y: 80.,
        width: 1100.,
        height: 760.,
        maximized: true,
        minimized: false,
    };
    let hidden = codexbar_store::prefs::WindowPlacement {
        maximized: false,
        minimized: true,
        ..shown.clone()
    };
    let saved = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        codexbar_store::prefs::DashboardPrefs::load(&settings.0)
            .window_placement()
            .cloned()
    };
    // A sample is saved once it is seen twice in a row.
    for seen in [shown.clone(), shown.clone()] {
        dashboard.update(cx, |dashboard, cx| dashboard.note_placement_for_test(seen, cx));
    }
    assert_eq!(saved(cx), Some(shown.clone()));
    for seen in [hidden.clone(), hidden] {
        dashboard.update(cx, |dashboard, cx| dashboard.note_placement_for_test(seen, cx));
    }
    assert_eq!(
        saved(cx),
        Some(codexbar_store::prefs::WindowPlacement {
            minimized: true,
            ..shown
        })
    );
}

// #336: a demo whose preferences are saved to a folder (a capture build's CODEXBAR_DEMO_PREFS) saves its placement
// there, so its window can be restarted and checked; with in-memory preferences it saves nothing.
#[gpui_kit::test]
fn a_demo_with_saved_preferences_saves_its_window_placement(cx: &mut TestAppContext) {
    let settings = TempSettings::new("placement-demo", "{}");
    let (handle, _dashboard) = open_dashboard_sized(cx, &settings, size(px(1100.), px(760.)));
    cx.simulate_window_resize(handle, size(px(1150.), px(780.)));
    cx.executor().advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0)
        .window_placement()
        .cloned()
        .expect("the demo's placement is in its dashboard.json");
    assert_eq!((saved.width, saved.height), (1150., 780.));
}

#[gpui_kit::test]
fn a_demo_with_in_memory_preferences_saves_no_window_placement(cx: &mut TestAppContext) {
    let settings = TempSettings::new("placement-demo-memory", "{}");
    let (handle, _dashboard) = open_dashboard_sized(cx, &settings, size(px(1100.), px(760.)));
    cx.update(crate::prefs_hub::PrefsHub::init_in_memory);
    cx.simulate_window_resize(handle, size(px(1150.), px(780.)));
    cx.executor().advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    assert!(
        cx.update(|cx| crate::prefs_hub::PrefsHub::window_placement(cx))
            .is_none()
    );
    assert!(
        codexbar_store::prefs::DashboardPrefs::load(&settings.0)
            .window_placement()
            .is_none()
    );
}

// The Resets column always says how long is left (#196), never a weekday, time or date.

#[gpui_kit::test]
fn the_resets_column_always_shows_time_left(cx: &mut TestAppContext) {
    let settings = TempSettings::new("resets-relative", "{}");
    let now = chrono::Utc::now();
    let window = |id: &str, provider: Provider, ahead: chrono::Duration| {
        AccountSnapshot::new(
            AccountId::new(id),
            provider,
            vec![Metric::Window {
                label: "Weekly".into(),
                used: 0.4,
                resets_at: now + ahead,
                pace: None,
                length: None,
            }],
            now,
        )
    };
    let provider: Arc<dyn UsageProvider> = Arc::new(FixedProvider(vec![
        window("soon", Provider::Claude, chrono::Duration::minutes(38)),
        window(
            "days",
            Provider::Codex,
            chrono::Duration::days(8) + chrono::Duration::hours(2),
        ),
        window("weeks", Provider::Grok, chrono::Duration::days(40)),
        window("months", Provider::Cursor, chrono::Duration::days(95)),
    ]));
    let _dashboard = open_live_fixed(cx, &settings, vec![provider]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(label(cx, handle, "resets-soon").as_deref(), Some("Resets: in 38m"));
    assert_eq!(label(cx, handle, "resets-days").as_deref(), Some("Resets: in 8d"));
    assert_eq!(label(cx, handle, "resets-weeks").as_deref(), Some("Resets: in 40d"));
    assert_eq!(label(cx, handle, "resets-months").as_deref(), Some("Resets: in 3mo 5d"));
}

// Every bar carries the share projected by the reset (#197): faded past the solid share, named in the label.

#[gpui_kit::test]
fn a_bar_names_the_projected_share_when_the_metric_has_a_pace(cx: &mut TestAppContext) {
    let settings = TempSettings::new("projected-bars", "{}");
    let now = chrono::Utc::now();
    let window = |id: &str, pace: Option<codexbar_core::Pace>| {
        AccountSnapshot::new(
            AccountId::new(id),
            Provider::Claude,
            vec![Metric::Window {
                label: "Weekly".into(),
                used: 0.42,
                resets_at: now + chrono::Duration::days(2),
                pace,
                length: None,
            }],
            now,
        )
    };
    // 1%/h with 48h left on top of 42%: 90% at the reset, near the limit (#234).
    let paced = window("paced", Some(codexbar_core::Pace::per_hour(0.01)));
    let young = AccountSnapshot::new(
        AccountId::new("young"),
        Provider::Claude,
        vec![Metric::Window {
            label: "Weekly".into(),
            used: 0.42,
            resets_at: now + chrono::Duration::days(7) - chrono::Duration::minutes(30),
            pace: None,
            length: Some(chrono::Duration::days(7)),
        }],
        now,
    );
    let over = AccountSnapshot::new(
        AccountId::new("over"),
        Provider::Codex,
        vec![Metric::Window {
            label: "5-hour window".into(),
            used: 0.91,
            resets_at: now + chrono::Duration::hours(1),
            pace: Some(codexbar_core::Pace::per_hour(0.2)),
            length: None,
        }],
        now,
    );
    // A used-up window the account's credits carry (#150), and a spend cap with no reset (Claude's extra usage).
    let covered = AccountSnapshot::new(
        AccountId::new("covered"),
        Provider::Codex,
        vec![
            Metric::Window {
                label: "5-hour window".into(),
                used: 1.0,
                resets_at: now + chrono::Duration::hours(2),
                pace: Some(codexbar_core::Pace::per_hour(0.2)),
                length: None,
            },
            Metric::Credits {
                label: "Credits".into(),
                balance: Some(12.0),
                start: None,
            },
        ],
        now,
    );
    let capped = AccountSnapshot::new(
        AccountId::new("capped"),
        Provider::Claude,
        vec![Metric::Spend {
            label: "Extra usage".into(),
            spent: codexbar_core::Money::from_cents(420),
            limit: Some(codexbar_core::Money::from_cents(2000)),
            resets_at: None,
            pace: None,
        }],
        now,
    );
    let empty = AccountSnapshot::new(
        AccountId::new("empty"),
        Provider::Codex,
        vec![Metric::Window {
            label: "Weekly".into(),
            used: 0.,
            resets_at: now + chrono::Duration::days(6),
            pace: Some(codexbar_core::Pace::per_hour(0.01)),
            length: Some(chrono::Duration::days(7)),
        }],
        now,
    );
    let provider: Arc<dyn UsageProvider> = Arc::new(FixedProvider(vec![paced, young, over, covered, capped, empty]));
    let _dashboard = open_live_fixed(cx, &settings, vec![provider]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(
        label(cx, handle, "at-reset-empty").as_deref(),
        Some("Weekly at reset: no forecast")
    );
    assert_eq!(
        label(cx, handle, "at-reset-covered").as_deref(),
        Some("5-hour window at reset: covered by credits"),
        "credits carry it: neither runs out nor reached"
    );
    assert_eq!(
        label(cx, handle, "at-reset-capped").as_deref(),
        Some("Extra usage at reset: not applicable"),
        "no reset, nothing to forecast"
    );
    assert_eq!(
        label(cx, handle, "progress-cell-paced").as_deref(),
        Some("42% used, 90% at reset · near limit")
    );
    assert_eq!(
        label(cx, handle, "progress-cell-young").as_deref(),
        Some("42% used, ≥9999% early at reset"),
        "early estimates are marked and bounded"
    );
    assert_eq!(
        label(cx, handle, "progress-cell-over").as_deref(),
        Some("91% used, 111% at reset · runs out in 27m"),
        "a projection past the limit says its share at the reset and when it runs out (#234)"
    );
    // The "At reset" column says the same in words beside the bar (#234), as the Pi dashboard's does.
    assert_eq!(
        label(cx, handle, "at-reset-over").as_deref(),
        Some("5-hour window: 111% at reset · runs out in 27m")
    );
    assert_eq!(
        label(cx, handle, "at-reset-paced").as_deref(),
        Some("Weekly: 90% at reset · near limit")
    );
    assert_eq!(
        label(cx, handle, "at-reset-young").as_deref(),
        Some("Weekly: ≥9999% early at reset")
    );
    assert!(
        visible(cx, handle, "progress-cell-paced-bar"),
        "the bar itself is drawn"
    );
    // The tick marks where the projection ends (#213): 90% of the limit sits at 72% of the bar on its 0 to 125%
    // scale (#234), standing proud of it above and below, and none on a bar with nothing projected.
    let (bar, tick) = cx
        .update_window(handle, |_, window, _| {
            (
                window.find("progress-cell-paced-bar").bounds(),
                window.find("progress-cell-paced-projected").bounds(),
            )
        })
        .unwrap();
    let centre = f32::from(tick.left() + tick.size.width / 2.);
    let expected = f32::from(bar.left() + bar.size.width * 0.72);
    assert!(
        (centre - expected).abs() <= 1.5,
        "tick at {centre}, expected {expected}"
    );
    assert!(
        tick.top() < bar.top() && tick.bottom() > bar.bottom(),
        "the tick stands proud of the bar"
    );
    assert!(
        !visible(cx, handle, "progress-cell-young-projected"),
        "nothing projected, no tick"
    );
    // The limit marker stands at 100%, four fifths of the bar (#234). Past the limit the overrun starts at the marker
    // and the tick sits where the projection ends, at 111%.
    let (over_bar, over_tick, limit, overrun) = cx
        .update_window(handle, |_, window, _| {
            (
                window.find("progress-cell-over-bar").bounds(),
                window.find("progress-cell-over-projected").bounds(),
                window.find("progress-cell-over-limit").bounds(),
                window.find("progress-cell-over-over").bounds(),
            )
        })
        .unwrap();
    let at = |share: f32| f32::from(over_bar.left() + over_bar.size.width * share);
    let centre = |bounds: gpui_kit::Bounds<gpui_kit::Pixels>| f32::from(bounds.left() + bounds.size.width / 2.);
    assert!((centre(limit) - at(0.8)).abs() <= 1.0, "the limit marker at 100%");
    assert!(
        limit.top() < over_bar.top() && limit.bottom() > over_bar.bottom(),
        "the marker stands proud of the bar"
    );
    assert!(
        (f32::from(overrun.left()) - at(0.8)).abs() <= 1.0,
        "the overrun starts at the marker"
    );
    assert!(
        (f32::from(overrun.right()) - at(0.888)).abs() <= 1.0,
        "and ends at 111%"
    );
    assert!((centre(over_tick) - at(0.888)).abs() <= 1.5, "the tick at 111%");
}

// Focus-card charts keep their room at every zoom (#200): the card grows and the dashboard scrolls instead.

#[gpui_kit::test]
fn focus_card_charts_keep_their_minimum_height_at_every_zoom(cx: &mut TestAppContext) {
    let settings = TempSettings::new("chart-room", "{}");
    let (handle, _dashboard) = open_dashboard(cx, &settings);
    cx.run_until_parked();
    for level in [1.0, 1.5, 3.0] {
        cx.update(|cx| crate::zoom::set_level(level, cx));
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        // The chart slot keeps 11rem less its own padding; the chart element itself fills the rest.
        let floor = cx.update(|cx| f32::from(crate::zoom::scaled(11. * 16. - 24., cx)));
        for id in ["focus-window-plot", "focus-share"] {
            let height = cx
                .update_window(handle, |_, window, _| f32::from(window.find(id).bounds().size.height))
                .unwrap();
            assert!(height + 1. >= floor, "{id} at {level:.1}x: {height}px, floor {floor}px");
        }
        // Nothing the card holds runs past its right edge: the legend drops under the title and the takeaway wraps.
        let card = cx
            .update_window(handle, |_, window, _| window.find("focus-window-card").bounds())
            .unwrap();
        for id in [
            "focus-window-card-legend",
            "focus-window-card-takeaway",
            "focus-window-plot",
        ] {
            let bounds = cx
                .update_window(handle, |_, window, _| window.find(id).bounds())
                .unwrap();
            assert!(
                bounds.right() <= card.right() + px(1.) && bounds.left() >= card.left() - px(1.),
                "{id} at {level:.1}: {bounds:?} outside {card:?}"
            );
        }
    }
    cx.update(|cx| crate::zoom::set_level(1.0, cx));
}

#[gpui_kit::test]
fn snapshots_are_saved_after_a_refresh_without_secrets(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-persist", "{}");
    let codex = FakeProvider::new(Provider::Codex, "codex-1", Some(0.3));
    let _dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();

    let text = std::fs::read_to_string(settings.0.join("snapshots.json")).unwrap();
    assert!(text.contains("\"codex-1\""));
    assert!(!text.contains("sk-test-secret"), "only usage is stored");
    assert!(!text.contains("pending:"), "placeholders aren't stored");
    let restored = codexbar_store::snapshots::load_snapshots(&settings.0);
    assert_eq!(restored.len(), 1);
}

#[cfg(windows)]
#[gpui_kit::test]
fn the_widget_snapshot_follows_each_refresh_without_secrets(cx: &mut TestAppContext) {
    use codexbar_store::widgets::{WidgetHealth, load_widget_snapshot};
    let settings = TempSettings::new("widgets-feed", "{}");
    let codex = FakeProvider::new(Provider::Codex, "codex-1", Some(0.3));
    let _dashboard = open_live(cx, &settings, vec![codex]);
    cx.run_until_parked();

    // The widget provider reads this file (#94): the account, its display value and that it is current.
    let snapshot = load_widget_snapshot(&settings.0).expect("the dashboard wrote widgets.json");
    assert_eq!(snapshot.accounts.len(), 1);
    let account = &snapshot.accounts[0];
    assert_eq!(account.id, "codex-1");
    assert_eq!(account.health, WidgetHealth::Fresh);
    assert!(account.metrics.iter().any(|metric| metric.used_percent == Some(30.0)));
    let text = std::fs::read_to_string(settings.0.join("widgets.json")).unwrap();
    assert!(!text.contains("sk-test-secret"), "only display values are written");
}

#[gpui_kit::test]
fn each_configured_account_of_one_provider_loads_and_fails_on_its_own(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-siblings", "{}");
    let first = FakeProvider::for_account(Provider::OpenRouter, "or-1", Some(0.4));
    let second = FakeProvider::for_account(Provider::OpenRouter, "or-2", None);
    let dashboard = open_live(cx, &settings, vec![first, second]);

    let mut before = ids(cx, &dashboard);
    before.sort();
    assert_eq!(before, vec!["or-1", "or-2"], "a Loading row per configured account");
    cx.run_until_parked();

    let mut after = ids(cx, &dashboard);
    after.sort();
    assert_eq!(after, vec!["or-1", "or-2"], "no duplicates");
    assert_eq!(
        state(cx, &dashboard, "or-1"),
        AccountState::Fresh,
        "a sibling's failure doesn't touch it"
    );
    assert!(matches!(state(cx, &dashboard, "or-2"), AccountState::Unavailable(_)));
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let tag = label(cx, handle, "state-or-2").unwrap();
    assert!(
        tag.starts_with("Unavailable. Couldn't fetch usage:"),
        "a failed first fetch isn't stale: {tag}"
    );
}

#[gpui_kit::test]
fn snapshots_of_accounts_no_longer_enabled_are_not_restored(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-restore-filter", "{}");
    let now = chrono::Utc::now();
    let kept = AccountSnapshot::new(AccountId::new("claude-1"), Provider::Claude, Vec::new(), now);
    let gone = AccountSnapshot::new(AccountId::new("cursor-1"), Provider::Cursor, Vec::new(), now);
    codexbar_store::snapshots::save_snapshots(&settings.0, &[kept, gone]).unwrap();
    // Only Claude is configured now.
    let dashboard = open_live(
        cx,
        &settings,
        vec![FakeProvider::new(Provider::Claude, "claude-1", Some(0.2))],
    );
    assert_eq!(ids(cx, &dashboard), vec!["claude-1"]);
}

#[gpui_kit::test]
fn retrying_one_account_leaves_its_siblings_and_the_schedule_alone(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-retry-account", "{}");
    let first = FakeProvider::for_account(Provider::OpenRouter, "or-1", Some(0.4));
    let second = FakeProvider::for_account(Provider::OpenRouter, "or-2", None);
    let dashboard = open_live(cx, &settings, vec![first.clone(), second.clone()]);
    cx.run_until_parked();
    let refreshed_at = cx.update(|cx| dashboard.read(cx).last_refresh_for_test());

    second.set(Some(0.3));
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "retry-OpenRouter-or-2");
    assert_eq!(
        (first.calls(), second.calls()),
        (1, 2),
        "only the failed account is fetched again"
    );
    assert_eq!(state(cx, &dashboard, "or-2"), AccountState::Fresh);
    assert_eq!(state(cx, &dashboard, "or-1"), AccountState::Fresh);
    assert_eq!(
        cx.update(|cx| dashboard.read(cx).last_refresh_for_test()),
        refreshed_at,
        "a retry doesn't push back the next full refresh"
    );
}

#[gpui_kit::test]
fn a_real_account_without_metrics_is_saved_like_any_other(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-empty-account", "{}");
    // Usage `None` makes the fake fail; an account with no metrics is a success with nothing to show.
    let copilot = FakeProvider::new(Provider::Copilot, "copilot-octocat", Some(0.0));
    copilot.set_empty();
    let _dashboard = open_live(cx, &settings, vec![copilot]);
    cx.run_until_parked();
    let saved = codexbar_store::snapshots::load_snapshots(&settings.0);
    assert_eq!(saved.len(), 1, "it is a real account, not a placeholder");
    assert_eq!(saved[0].id().as_str(), "copilot-octocat");
}

#[gpui_kit::test]
fn configured_accounts_fetched_successfully_are_saved(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-save-configured", "{}");
    let first = FakeProvider::for_account(Provider::OpenRouter, "or-1", Some(0.4));
    let _dashboard = open_live(cx, &settings, vec![first]);
    cx.run_until_parked();
    let saved = codexbar_store::snapshots::load_snapshots(&settings.0);
    let ids: Vec<&str> = saved.iter().map(|account| account.id().as_str()).collect();
    assert_eq!(
        ids,
        vec!["or-1"],
        "its placeholder shared the id, but it is a real account now"
    );
}

#[gpui_kit::test]
fn sibling_accounts_are_named_by_their_labels(cx: &mut TestAppContext) {
    let settings = TempSettings::new("lifecycle-labels", "{}");
    let first = FakeProvider::for_account(Provider::OpenRouter, "or-1", None);
    let second = FakeProvider::for_account(Provider::OpenRouter, "or-2", None);
    let dashboard = open_live(cx, &settings, vec![first, second]);
    let names = |cx: &mut TestAppContext| {
        let mut names = cx.update(|cx| dashboard.read(cx).display_names_for_test());
        names.sort();
        names
    };
    assert_eq!(
        names(cx),
        vec!["OpenRouter · Personal", "OpenRouter · Team"],
        "placeholders carry the labels"
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let retry = cx
        .update_window(handle, |_, window, _| {
            window.find("retry-OpenRouter-or-2").label().map(str::to_owned)
        })
        .unwrap();
    assert_eq!(retry.as_deref(), Some("Retry OpenRouter · Team"));
}

/// A provider serving several users that reports each user's outcome, like Copilot with two GitHub accounts.
struct FakeMultiProvider {
    outcomes: Mutex<Vec<(&'static str, Option<f64>)>>,
}

impl UsageProvider for FakeMultiProvider {
    fn name(&self) -> &'static str {
        Provider::Copilot.display_name()
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        unreachable!("the dashboard asks for per-account outcomes")
    }

    fn fetch_outcomes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
        use codexbar_providers::AccountOutcome;
        Ok(self
            .outcomes
            .lock()
            .unwrap()
            .iter()
            .map(|(user, used)| match used {
                Some(used) => AccountOutcome::Fresh(
                    AccountSnapshot::new(
                        AccountId::new(format!("copilot-{user}")),
                        Provider::Copilot,
                        vec![Metric::Window {
                            label: "Weekly".into(),
                            used: *used,
                            resets_at: fake_resets_at(),
                            pace: None,
                            length: None,
                        }],
                        now,
                    )
                    .with_label(*user),
                ),
                None => AccountOutcome::Failed {
                    account: AccountId::new(format!("copilot-{user}")),
                    label: Some((*user).to_owned()),
                    error: ProviderError::Network,
                },
            })
            .collect())
    }
}

#[gpui_kit::test]
fn one_user_failing_keeps_its_last_good_usage_and_snapshot(cx: &mut TestAppContext) {
    use codexbar_store::HistoryStore;
    let settings = TempSettings::new("outcomes-partial", "{}");
    cx.update(|cx| {
        gpui_kit::init(cx);
        // Dialogs slide in over real time; a slow machine would click a button mid-slide and miss it.
        cx.set_reduce_motion(true);
        theme::init(cx);
        SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default()));
        crate::prefs_hub::PrefsHub::init(cx, &settings.0);
        zoom::init(cx);
        crate::notifications::Notifications::init(cx, Arc::new(RecordingNotifier::default()), false);
    });
    let provider = Arc::new(FakeMultiProvider {
        outcomes: Mutex::new(vec![("ada", Some(0.3)), ("bob", Some(0.6))]),
    });
    let factory_provider = provider.clone();
    let factory: crate::dashboard::ProviderFactory =
        Arc::new(move |_| vec![factory_provider.clone() as Arc<dyn UsageProvider>]);
    let mut dashboard = None;
    cx.open_window(size(px(1440.), px(960.)), |window, cx| {
        let source = DataSource::Live {
            history: Arc::new(Mutex::new(HistoryStore::in_memory(chrono::Duration::days(30)))),
            providers: factory,
        };
        let view = cx.new(|cx| Dashboard::new(source, window, cx));
        dashboard = Some(view.clone());
        Root::new(view, window, cx)
    });
    let dashboard = dashboard.unwrap();
    cx.run_until_parked();

    // Bob's next fetch fails while Ada's succeeds.
    *provider.outcomes.lock().unwrap() = vec![("ada", Some(0.4)), ("bob", None)];
    refresh(cx, &dashboard);
    let mut shown = ids(cx, &dashboard);
    shown.sort();
    assert_eq!(
        shown,
        vec!["copilot-ada", "copilot-bob"],
        "Bob stays with his last good usage"
    );
    assert_eq!(state(cx, &dashboard, "copilot-ada"), AccountState::Fresh);
    assert!(matches!(state(cx, &dashboard, "copilot-bob"), AccountState::Failed(_)));
    let saved: Vec<String> = codexbar_store::snapshots::load_snapshots(&settings.0)
        .iter()
        .map(|account| account.id().as_str().to_owned())
        .collect();
    assert!(
        saved.contains(&"copilot-bob".to_owned()),
        "his snapshot survives a restart"
    );
}

#[gpui_kit::test]
fn provider_messages_show_with_the_focused_account(cx: &mut TestAppContext) {
    let settings = TempSettings::new("messages", "{}");
    let saved = AccountSnapshot::new(
        AccountId::new("claude-1"),
        Provider::Claude,
        Vec::new(),
        chrono::Utc::now(),
    )
    .with_message("Usage is delayed by up to an hour");
    codexbar_store::snapshots::save_snapshots(&settings.0, &[saved]).unwrap();
    // The provider is down, so the restored snapshot (and its message) stays.
    let _dashboard = open_live(
        cx,
        &settings,
        vec![FakeProvider::new(Provider::Claude, "claude-1", None)],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let message = cx
        .update_window(handle, |_, window, _| {
            window
                .try_find(("provider-message", 0usize))
                .and_then(|found| found.label().map(str::to_owned))
        })
        .unwrap();
    assert_eq!(message.as_deref(), Some("Usage is delayed by up to an hour"));
}

/// The accessibility value of the element with `id` in the first window, after a fresh frame.
fn value_of(cx: &mut TestAppContext, id: impl Into<gpui_kit::ElementId> + Clone) -> Option<String> {
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(handle, |_, window, _| {
        window
            .try_find(id.clone())
            .and_then(|found| found.value().map(str::to_owned))
    })
    .unwrap()
}

/// The aria label of the element with `id` in the first window, after a fresh frame.
fn label_of(cx: &mut TestAppContext, id: impl Into<gpui_kit::ElementId> + Clone) -> Option<String> {
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(handle, |_, window, _| {
        window
            .try_find(id.clone())
            .and_then(|found| found.label().map(str::to_owned))
    })
    .unwrap()
}

#[gpui_kit::test]
fn the_focused_account_shows_its_alert_and_keeps_it_after_notifying(cx: &mut TestAppContext) {
    let settings = TempSettings::new("alert-details", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let provider = FakeProvider::new(Provider::Claude, "claude-1", Some(0.86));
    let dashboard = open_live(cx, &settings, vec![provider.clone()]);
    cx.run_until_parked();
    let strongest = label_of(cx, "alert-strongest").expect("an alert is shown");
    assert!(
        strongest.starts_with("Usage alert: Weekly. 86% · Alert at 80% · resets in "),
        "{strongest}"
    );
    // A refresh that sends no new notification keeps the alert on screen.
    refresh(cx, &dashboard);
    assert!(label_of(cx, "alert-strongest").is_some());
    // Once usage falls below the recovery line, it goes.
    provider.set(Some(0.4));
    refresh(cx, &dashboard);
    assert_eq!(label_of(cx, "alert-strongest"), None);
    assert_eq!(
        label_of(cx, "projected-status"),
        None,
        "observed usage, not a projection"
    );
}

const MANUAL_ORDER: &str = r#"{ "version": 1, "orderMode": "manual" }"#;

fn shown_ids(cx: &mut TestAppContext, dashboard: &Entity<Dashboard>) -> Vec<String> {
    cx.update(|cx| dashboard.read(cx).account_ids())
}

#[gpui_kit::test]
fn groups_arrange_the_table_and_are_saved(cx: &mut TestAppContext) {
    let settings = TempSettings::new("groups", "{}");
    std::fs::write(settings.0.join("dashboard.json"), MANUAL_ORDER).unwrap();
    let dashboard = open_live(
        cx,
        &settings,
        vec![
            FakeProvider::new(Provider::Cursor, "cursor", Some(0.9)),
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.2)),
            FakeProvider::new(Provider::Codex, "codex", Some(0.5)),
        ],
    );
    cx.run_until_parked();
    // Without groups: provider order, not fetch order or urgency.
    assert_eq!(shown_ids(cx, &dashboard), ["codex", "claude-1", "cursor"]);
    cx.update(|cx| {
        crate::prefs_hub::PrefsHub::update_layout(cx, |layout| {
            let work = layout.create_group("Work")?;
            layout.assign("cursor", Some(&work))
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        shown_ids(cx, &dashboard),
        ["cursor", "codex", "claude-1"],
        "Work, then Ungrouped"
    );
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert_eq!(saved.layout().group_of("cursor").map(|g| g.name.as_str()), Some("Work"));
}

#[gpui_kit::test]
fn move_down_reorders_the_focused_account_within_its_group(cx: &mut TestAppContext) {
    let settings = TempSettings::new("groups-move", "{}");
    std::fs::write(settings.0.join("dashboard.json"), MANUAL_ORDER).unwrap();
    let dashboard = open_live(
        cx,
        &settings,
        vec![
            FakeProvider::new(Provider::Codex, "codex", Some(0.5)),
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.2)),
        ],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.select_row(0, cx)));
    cx.run_until_parked();
    click(cx, handle, "move-down");
    assert_eq!(shown_ids(cx, &dashboard), ["claude-1", "codex"]);
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert_eq!(saved.layout().order(), ["claude-1".to_owned(), "codex".to_owned()]);
}

/// Drags one element's center to another's: press, eight moves with the button held, release.
fn drag(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    from: impl Into<gpui_kit::ElementId>,
    to: impl Into<gpui_kit::ElementId>,
) {
    let (from, to) = (from.into(), to.into());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.drag_to(from, to, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn dragging_a_row_reorders_the_account_and_saves_the_order(cx: &mut TestAppContext) {
    let settings = TempSettings::new("drag-rows", "{}");
    std::fs::write(settings.0.join("dashboard.json"), MANUAL_ORDER).unwrap();
    let dashboard = open_live(
        cx,
        &settings,
        vec![
            FakeProvider::new(Provider::Codex, "codex", Some(0.5)),
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.2)),
            FakeProvider::new(Provider::Cursor, "cursor", Some(0.4)),
        ],
    );
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), ["codex", "claude-1", "cursor"]);
    let handle = cx.windows()[0];
    // Released on the lower half of the last row: the account goes after it (#178).
    drag(cx, handle, ("row", 0usize), ("row", 2usize));
    assert_eq!(shown_ids(cx, &dashboard), ["claude-1", "cursor", "codex"]);
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert_eq!(
        saved.layout().order(),
        ["claude-1".to_owned(), "cursor".to_owned(), "codex".to_owned()]
    );
    // A plain click still focuses the row.
    click(cx, handle, ("row", 1usize));
    assert_eq!(
        cx.update(|cx| dashboard.read(cx).selected_id()).as_deref(),
        Some("cursor")
    );
}

#[gpui_kit::test]
fn dragging_a_row_in_smart_order_switches_to_manual(cx: &mut TestAppContext) {
    let settings = TempSettings::new("drag-smart", "{}");
    let dashboard = open_live(
        cx,
        &settings,
        vec![
            FakeProvider::new(Provider::Codex, "codex", Some(0.2)),
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.97)),
            FakeProvider::new(Provider::Cursor, "cursor", Some(0.85)),
        ],
    );
    cx.run_until_parked();
    // A saved manual order that Smart doesn't show: codex, cursor, claude-1.
    cx.update(|cx| {
        crate::prefs_hub::PrefsHub::update_layout(cx, |layout| {
            let ids = ["codex", "claude-1", "cursor"].map(String::from);
            layout.move_account("claude-1", 1, &ids);
            Ok::<_, codexbar_core::layout::LayoutError>(())
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), ["claude-1", "cursor", "codex"], "Smart");
    let handle = cx.windows()[0];
    // Released on the lower half of the last row: after it, in the order the screen showed, not the stale manual
    // order. Smart order would hide the move, so the drop switches to Manual and saves the order shown.
    drag(cx, handle, ("row", 0usize), ("row", 2usize));
    assert_eq!(shown_ids(cx, &dashboard), ["cursor", "codex", "claude-1"]);
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert_eq!(saved.layout().mode(), codexbar_core::layout::OrderMode::Manual);
    assert_eq!(
        saved.layout().order(),
        ["cursor".to_owned(), "codex".to_owned(), "claude-1".to_owned()]
    );
}

#[gpui_kit::test]
fn a_row_cannot_be_dropped_inside_another_group(cx: &mut TestAppContext) {
    let settings = TempSettings::new("drag-groups", "{}");
    std::fs::write(settings.0.join("dashboard.json"), MANUAL_ORDER).unwrap();
    let dashboard = open_live(
        cx,
        &settings,
        vec![
            FakeProvider::new(Provider::Cursor, "cursor", Some(0.9)),
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.2)),
            FakeProvider::new(Provider::Codex, "codex", Some(0.5)),
        ],
    );
    cx.run_until_parked();
    cx.update(|cx| {
        crate::prefs_hub::PrefsHub::update_layout(cx, |layout| {
            let work = layout.create_group("Work")?;
            layout.assign("cursor", Some(&work))?;
            layout.assign("codex", Some(&work))
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        shown_ids(cx, &dashboard),
        ["codex", "cursor", "claude-1"],
        "Work, then Ungrouped"
    );
    let handle = cx.windows()[0];
    // The gap between the two Work accounts is inside another group for claude-1: refused, nothing saved.
    drag(cx, handle, ("row", 2usize), ("row", 0usize));
    assert_eq!(shown_ids(cx, &dashboard), ["codex", "cursor", "claude-1"]);
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert!(saved.layout().order().is_empty(), "{:?}", saved.layout().order());
    // The gap under the last Work account is the end of Work for a Work account, even with Ungrouped below it.
    drag(cx, handle, ("row", 0usize), ("row", 1usize));
    assert_eq!(shown_ids(cx, &dashboard), ["cursor", "codex", "claude-1"]);
}

#[gpui_kit::test]
fn minute_ticks_refresh_compact_history_and_smart_order_without_a_fetch(cx: &mut TestAppContext) {
    use codexbar_store::summary::Point;
    let settings = TempSettings::new("minute-history-order", r#"{ "refreshIntervalSeconds": 0 }"#);
    let base = chrono::Utc::now();
    let account = |id: &str, provider, used, resets, pace| {
        AccountSnapshot::new(
            AccountId::new(id),
            provider,
            vec![Metric::Window {
                label: "Weekly".into(),
                used,
                resets_at: base + resets,
                pace,
                length: None,
            }],
            base,
        )
    };
    let dashboard = open_live_fixed(
        cx,
        &settings,
        vec![Arc::new(FixedProvider(vec![
            account(
                "codex-clock",
                Provider::Codex,
                0.7,
                chrono::Duration::hours(4),
                Some(codexbar_core::Pace::per_hour(0.1)),
            ),
            account("claude-clock", Provider::Claude, 0.85, chrono::Duration::days(1), None),
        ]))],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    assert_eq!(shown_ids(cx, &dashboard), ["codex-clock", "claude-clock"]);
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.select_row(0, cx)));
    let fetched = cx.update(|cx| dashboard.read(cx).last_refresh_for_test());
    let first_tick = base + chrono::Duration::minutes(2);
    cx.update(|cx| {
        let dashboard = dashboard.read(cx);
        let metric = dashboard.account("codex-clock").unwrap().metrics()[0].key();
        dashboard
            .history()
            .lock()
            .unwrap()
            .insert_points("codex-clock", &metric, &[Point::new(first_tick, 0.42)]);
        crate::sus::capture_time(first_tick, cx);
    });
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    let compact = label(cx, handle, "trend-cell-codex-clock").unwrap();
    assert!(compact.contains("Latest 42%"), "{compact}");
    assert_eq!(
        shown_ids(cx, &dashboard),
        ["codex-clock", "claude-clock"],
        "the first minute update did not replace the order"
    );
    assert_eq!(
        cx.update(|cx| dashboard.read(cx).selected_id()).as_deref(),
        Some("codex-clock")
    );
    // The same pace no longer projects Codex running out before reset; selection follows its id.
    cx.update(|cx| crate::sus::capture_time(base + chrono::Duration::hours(2), cx));
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), ["claude-clock", "codex-clock"]);
    assert_eq!(
        cx.update(|cx| dashboard.read(cx).selected_id()).as_deref(),
        Some("codex-clock")
    );
    // Manual order is left alone on later minute ticks.
    click(cx, handle, ("order-mode", 1usize));
    let manual = shown_ids(cx, &dashboard);
    cx.update(|cx| crate::sus::capture_time(base + chrono::Duration::minutes(121), cx));
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), manual);
    assert_eq!(
        cx.update(|cx| dashboard.read(cx).last_refresh_for_test()),
        fetched,
        "no provider fetch was needed"
    );
}

#[gpui_kit::test]
fn a_refresh_interval_too_long_for_a_date_waits_instead_of_panicking(cx: &mut TestAppContext) {
    // settings.json can be edited by hand: an interval no date can hold still shows and ticks, and doesn't fetch again.
    let settings = TempSettings::new(
        "huge-refresh-interval",
        r#"{ "refreshIntervalSeconds": 9000000000000000000 }"#,
    );
    let base = chrono::Utc::now();
    let account = AccountSnapshot::new(
        AccountId::new("claude-huge-interval"),
        Provider::Claude,
        vec![Metric::Window {
            label: "Weekly".into(),
            used: 0.4,
            resets_at: base + chrono::Duration::days(3),
            pace: None,
            length: None,
        }],
        base,
    );
    let dashboard = open_live_fixed(cx, &settings, vec![Arc::new(FixedProvider(vec![account]))]);
    cx.run_until_parked();
    let fetched = cx.update(|cx| dashboard.read(cx).last_refresh_for_test());
    assert!(fetched.is_some(), "the first refresh runs");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), ["claude-huge-interval"]);
    assert_eq!(
        cx.update(|cx| dashboard.read(cx).last_refresh_for_test()),
        fetched,
        "no second fetch inside the interval"
    );
}

#[gpui_kit::test]
fn smart_order_puts_urgent_accounts_first_and_manual_comes_back(cx: &mut TestAppContext) {
    let settings = TempSettings::new("smart-order", "{}");
    let dashboard = open_live(
        cx,
        &settings,
        vec![
            FakeProvider::new(Provider::Codex, "codex", Some(0.2)),
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.97)),
            FakeProvider::new(Provider::Cursor, "cursor", Some(0.85)),
        ],
    );
    cx.run_until_parked();
    // Smart by default: Limit soon, then Watch, then calm.
    assert_eq!(shown_ids(cx, &dashboard), ["claude-1", "cursor", "codex"]);
    // Manual shows the default order; Smart never wrote to it.
    let handle = cx.windows()[0];
    click(cx, handle, ("order-mode", 1usize));
    assert_eq!(shown_ids(cx, &dashboard), ["codex", "claude-1", "cursor"]);
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert_eq!(saved.layout().mode(), codexbar_core::layout::OrderMode::Manual);
    assert!(saved.layout().order().is_empty());
    click(cx, handle, ("order-mode", 0usize));
    assert_eq!(shown_ids(cx, &dashboard), ["claude-1", "cursor", "codex"]);
}

#[gpui_kit::test]
fn smart_order_keeps_failed_accounts_visible_after_current_ones(cx: &mut TestAppContext) {
    let settings = TempSettings::new("smart-failed", "{}");
    let codex = FakeProvider::new(Provider::Codex, "codex", Some(0.1));
    let claude = FakeProvider::new(Provider::Claude, "claude-1", Some(0.1));
    let dashboard = open_live(cx, &settings, vec![codex.clone(), claude.clone()]);
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), ["codex", "claude-1"]);
    // Codex fails: its last known usage stays visible, below the account whose usage is current.
    codex.set(None);
    refresh(cx, &dashboard);
    assert_eq!(shown_ids(cx, &dashboard), ["claude-1", "codex"]);
}

#[gpui_kit::test]
fn smart_order_re_ranks_when_held_alerts_change(cx: &mut TestAppContext) {
    let settings = TempSettings::new("smart-alerts", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    // Both under the 80% alert; Codex is busier, so it leads.
    let dashboard = open_live(
        cx,
        &settings,
        vec![
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.77)),
            FakeProvider::new(Provider::Codex, "codex", Some(0.78)),
        ],
    );
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), ["codex", "claude-1"]);
    // Claude's usage alert is held (it dipped inside the recovery margin): it now outranks Codex, without a refresh.
    let key = cx.update(|cx| {
        let account = dashboard.read(cx).account("claude-1").unwrap();
        codexbar_core::alerts::alert_key(
            "claude-1",
            &codexbar_core::alerts::metric_slot(&account.metrics()[0]),
            codexbar_core::alerts::AlertKind::Usage,
        )
    });
    cx.update(|cx| crate::notifications::Notifications::seed_for_test(cx, [key].into_iter().collect()));
    cx.run_until_parked();
    assert_eq!(shown_ids(cx, &dashboard), ["claude-1", "codex"]);
}

// Settings (#91): navigation, refresh choices, the account dialog by keyboard, cancellation, removal, reset and
// secure-store failures, all headless.

fn open_settings_page(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    store: impl CredentialStore + 'static,
    page: usize,
) -> AnyWindowHandle {
    let dashboard = open_live_with(cx, settings, vec![], store);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(DashboardView::Settings, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click(format!("0-{page}"), cx)
    })
    .unwrap();
    cx.run_until_parked();
    handle
}

fn type_text(cx: &mut TestAppContext, handle: AnyWindowHandle, text: &str) {
    cx.update_window(handle, |_, window, cx| window.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}

fn saved_settings(settings: &TempSettings) -> codexbar_store::settings::Settings {
    codexbar_store::settings::Settings::load_or_default(&settings.0)
}

fn secret_of(cx: &mut TestAppContext, id: &str) -> Option<String> {
    cx.update(|cx| SettingsHub::global(cx).credentials().read(id)).unwrap()
}

/// Adds an OpenRouter account through the dialog, by keyboard: the Name field has focus with its text selected, and
/// Tab moves past the sign-in method to the key.
fn add_openrouter(cx: &mut TestAppContext, handle: AnyWindowHandle, name: &str, key: &str) {
    click(cx, handle, "add-OpenRouter");
    type_text(cx, handle, name);
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    type_text(cx, handle, key);
    click(cx, handle, "account-save");
}

fn exists(cx: &mut TestAppContext, handle: AnyWindowHandle, id: impl Into<gpui_kit::ElementId>) -> bool {
    let id = id.into();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .unwrap()
}

#[gpui_kit::test]
fn every_settings_section_can_be_opened(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-nav", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 0);
    // General, Accounts, Alerts, Groups, Appearance, Widgets (Windows only), About: each page shows its own controls.
    let mut marks: Vec<(usize, Option<&'static str>)> = vec![
        (0, None),
        (1, Some("add-OpenRouter")),
        (2, Some("alerts-status")),
        (3, Some("group-new")),
        (4, None),
    ];
    if cfg!(windows) {
        marks.push((5, None));
    }
    marks.push((ABOUT_PAGE, Some("open-repo")));
    // Last page first: once Accounts opens its list of providers, the sidebar's lower pages scroll out of view.
    for (page, mark) in marks.into_iter().rev() {
        cx.update_window(handle, |_, window, cx| {
            window.within("settings-sidebar").click(format!("0-{page}"), cx)
        })
        .unwrap();
        cx.run_until_parked();
        if let Some(mark) = mark {
            assert!(exists(cx, handle, mark), "page {page} shows {mark}");
        }
    }
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-0", cx)
    })
    .unwrap();
    cx.run_until_parked();
    let refresh = cx
        .update_window(handle, |_, window, _| {
            window
                .within("group-0")
                .within("item-0")
                .within("field")
                .find("btn")
                .label()
                .map(str::to_owned)
        })
        .unwrap();
    // Since gpui-kit 0.8 a settings field's control is named after its setting as well as its value (#224).
    assert_eq!(
        refresh.as_deref(),
        Some("Auto refresh: Every 2 minutes"),
        "General shows auto refresh"
    );
}

/// Settings › About's page index: after Widgets, which only Windows has.
const ABOUT_PAGE: usize = if cfg!(windows) { 6 } else { 5 };

#[cfg(windows)]
fn update_status(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Option<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find("update-status")
            .and_then(|found| found.label().map(str::to_owned))
    })
    .unwrap()
}

// The widget builder (#95): Settings › Widgets, page 5. Only Windows has widgets.
#[cfg(windows)]
mod widget_builder {
    use super::*;

    /// Opens the dropdown of `item` in `group` and picks the option `downs` places down (the first Down is the first).
    fn choose(cx: &mut TestAppContext, handle: AnyWindowHandle, group: usize, item: usize, downs: usize) {
        cx.update_window(handle, |_, window, cx| {
            window
                .within(format!("group-{group}"))
                .within(format!("item-{item}"))
                .within("field")
                .click("btn", cx)
        })
        .unwrap();
        cx.run_until_parked();
        for _ in 0..downs {
            press(cx, handle, "down");
        }
        press(cx, handle, "enter");
    }

    fn builder(cx: &mut TestAppContext) -> codexbar_store::widgets::WidgetBuilder {
        cx.update(|cx| crate::prefs_hub::PrefsHub::widget_builder(cx))
    }

    #[gpui_kit::test]
    fn the_widget_builder_adds_tiles_sets_modes_and_saves(cx: &mut TestAppContext) {
        use codexbar_store::widgets::TileMode;
        let settings = TempSettings::new("widget-builder", "{}");
        let (_dashboard, handle) = open_widget_builder(cx, &settings);

        // My tiles starts with only Add a tile; its second option is the first limit (after the placeholder).
        choose(cx, handle, 1, 0, 2);
        let tiles = builder(cx).tiles;
        assert_eq!(tiles.len(), 1, "one tile added");
        assert_eq!(tiles[0].mode, TileMode::Automatic);
        let first = tiles[0].clone();

        // The tile's dropdown: Automatic, Compact percentage, Full bar, Balance only, Urgent status, Remove tile.
        choose(cx, handle, 1, 0, 3);
        assert_eq!(builder(cx).tiles[0].mode, TileMode::Bar);

        // A second tile, then move it up.
        choose(cx, handle, 1, 1, 2);
        assert_eq!(builder(cx).tiles.len(), 2);
        assert_ne!(builder(cx).tiles[1], first);
        choose(cx, handle, 1, 1, 6);
        assert_eq!(
            builder(cx).tiles[1],
            codexbar_store::widgets::WidgetTile {
                mode: TileMode::Bar,
                ..first.clone()
            }
        );

        // Saved in dashboard.json, and sent to the widgets in widgets.json.
        let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
        assert_eq!(saved.widget_builder().tiles.len(), 2);
        let snapshot = codexbar_store::widgets::load_widget_snapshot(&settings.0).unwrap();
        assert_eq!(
            snapshot.builder.tiles,
            builder(cx).tiles,
            "the widgets get the tiles at once"
        );

        // Remove the first tile.
        choose(cx, handle, 1, 0, 6);
        assert_eq!(builder(cx).tiles.len(), 1);
    }

    #[gpui_kit::test]
    fn the_widget_preview_shows_each_layout(cx: &mut TestAppContext) {
        use codexbar_store::widgets::{TileMode, WidgetTile};
        let settings = TempSettings::new("widget-preview", "{}");
        let (_dashboard, handle) = open_widget_builder(cx, &settings);
        cx.update(|cx| {
            crate::prefs_hub::PrefsHub::update_widget_builder(cx, |builder| {
                for (account, mode) in [
                    ("codex-1", TileMode::Percent),
                    ("claude-1", TileMode::Status),
                    ("gone", TileMode::Bar),
                ] {
                    let snapshot = cx_metric(account);
                    builder.add(WidgetTile {
                        account: account.into(),
                        metric: snapshot,
                        mode,
                    });
                }
            })
        });
        cx.update_window(handle, |_, window, cx| {
            window.within("settings-sidebar").click("0-5-3", cx)
        })
        .unwrap();
        cx.run_until_parked();

        // Automatic previews all three sizes: one tile on small, two on medium, every tile on large.
        let label = |cx: &mut TestAppContext, id: (&'static str, usize)| {
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                window.try_find(id).and_then(|found| found.label().map(str::to_owned))
            })
            .unwrap()
        };
        assert_eq!(
            label(cx, ("widget-preview", 0)).as_deref(),
            Some("Small widget preview, 1 tiles")
        );
        assert_eq!(
            label(cx, ("widget-preview", 1)).as_deref(),
            Some("Medium widget preview, 2 tiles")
        );
        assert_eq!(
            label(cx, ("widget-preview", 2)).as_deref(),
            Some("Large widget preview, 3 tiles")
        );
        let removed = label(cx, ("preview-tile", 22)).unwrap();
        assert!(removed.starts_with("Removed account"), "{removed}");

        // Four tiles: one medium preview.
        click(cx, handle, ("preview-layout", 3usize));
        assert_eq!(
            label(cx, ("widget-preview", 1)).as_deref(),
            Some("Medium widget preview, 3 tiles")
        );
        assert!(label(cx, ("widget-preview", 0)).is_none());
        click(cx, handle, ("preview-layout", 1usize));
        assert_eq!(
            label(cx, ("widget-preview", 1)).as_deref(),
            Some("Medium widget preview, 1 tiles")
        );
    }

    #[gpui_kit::test]
    fn widget_settings_reset_after_confirming(cx: &mut TestAppContext) {
        use codexbar_store::widgets::{WidgetRefresh, WidgetTile};
        let settings = TempSettings::new("widget-reset", "{}");
        let (_dashboard, handle) = open_widget_builder(cx, &settings);
        cx.update(|cx| {
            crate::prefs_hub::PrefsHub::update_widget_builder(cx, |builder| {
                builder.add(WidgetTile {
                    account: "codex-1".into(),
                    metric: cx_metric("codex-1"),
                    mode: Default::default(),
                });
                builder.refresh = WidgetRefresh::FifteenMinutes;
            })
        });
        cx.update_window(handle, |_, window, cx| {
            window.within("settings-sidebar").click("0-5-4", cx)
        })
        .unwrap();
        cx.run_until_parked();
        click(cx, handle, "reset-widgets");
        press(cx, handle, "escape");
        assert_eq!(builder(cx).tiles.len(), 1, "cancel keeps the tiles");
        click(cx, handle, "reset-widgets");
        press(cx, handle, "enter");
        assert_eq!(builder(cx), codexbar_store::widgets::WidgetBuilder::default());
        assert_eq!(
            codexbar_store::prefs::DashboardPrefs::load(&settings.0).widget_builder(),
            &codexbar_store::widgets::WidgetBuilder::default()
        );
    }
}

fn open_widget_builder(cx: &mut TestAppContext, settings: &TempSettings) -> (Entity<Dashboard>, AnyWindowHandle) {
    let codex = FakeProvider::new(Provider::Codex, "codex-1", Some(0.3));
    let claude = FakeProvider::new(Provider::Claude, "claude-1", Some(0.8));
    let dashboard = open_live(cx, settings, vec![codex, claude]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(DashboardView::Settings, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-5", cx)
    })
    .unwrap();
    cx.run_until_parked();
    (dashboard, handle)
}

/// The metric key the fake providers report (their Weekly window).
fn cx_metric(_account: &str) -> String {
    "weekly".to_owned()
}

#[gpui_kit::test]
fn a_widget_tile_opens_its_account_and_metric(cx: &mut TestAppContext) {
    use crate::handoff::FocusRequest;
    let settings = TempSettings::new("widget-focus", "{}");
    let (dashboard, _handle) = open_widget_builder(cx, &settings);
    let request = FocusRequest {
        account: "claude-1".into(),
        metric: Some(cx_metric("claude-1")),
    };
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&request, cx)));
    cx.run_until_parked();
    let (selected, view, history) = cx.update(|cx| {
        let dashboard = dashboard.read(cx);
        (dashboard.selected_id(), dashboard.view(), dashboard.history_shown(cx))
    });
    assert_eq!(selected.as_deref(), Some("claude-1"));
    assert_eq!(view, DashboardView::Usage, "Settings gives way to the account");
    assert_eq!(history, Some(("claude-1".to_owned(), cx_metric("claude-1"))));

    // A tile for a removed account still opens CodexBar, on Usage.
    let gone = FocusRequest {
        account: "gone".into(),
        metric: None,
    };
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(DashboardView::Settings, cx)));
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&gone, cx)));
    assert_eq!(cx.update(|cx| dashboard.read(cx).view()), DashboardView::Usage);
    assert_eq!(
        cx.update(|cx| dashboard.read(cx).selected_id()).as_deref(),
        Some("claude-1")
    );
}

#[cfg(not(windows))]
#[gpui_kit::test]
fn about_has_no_package_updates_outside_windows(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-about", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), ABOUT_PAGE);
    assert!(!exists(cx, handle, "update-status"));
    assert!(!exists(cx, handle, "check-updates"));
    assert!(exists(cx, handle, "report-problem"));
}

#[cfg(windows)]
#[gpui_kit::test]
fn about_shows_the_build_and_where_updates_come_from(cx: &mut TestAppContext) {
    use crate::package::{UpdateState, Updates};
    let settings = TempSettings::new("settings-about", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), ABOUT_PAGE);
    // Tests run unpackaged: no channel to check, so Check now does nothing and there is nothing to install.
    let source = UpdateState::NotPackaged.label();
    assert_eq!(update_status(cx, handle).as_deref(), Some(source.as_str()));
    assert!(!exists(cx, handle, "install-update"));
    click(cx, handle, "check-updates");
    assert_eq!(
        update_status(cx, handle).as_deref(),
        Some(source.as_str()),
        "nothing to check"
    );

    // A package from the channel with a newer version offers to install it.
    cx.update(|cx| Updates::set_for_test(cx, UpdateState::Available { required: false }));
    let available = UpdateState::Available { required: false }.label();
    assert_eq!(update_status(cx, handle).as_deref(), Some(available.as_str()));
    assert!(exists(cx, handle, "install-update"));

    // A failed check says why, and can be tried again.
    cx.update(|cx| Updates::set_for_test(cx, UpdateState::Failed("The network path was not found.".into())));
    assert_eq!(
        update_status(cx, handle).as_deref(),
        Some("Couldn't update: The network path was not found.")
    );
    assert!(!exists(cx, handle, "install-update"));
    assert!(exists(cx, handle, "report-problem"));
}

#[gpui_kit::test]
fn auto_refresh_offers_the_standard_choices_and_saves_them(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-refresh", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 0);
    let choose = |cx: &mut TestAppContext, downs: usize| {
        cx.update_window(handle, |_, window, cx| {
            window
                .within("group-0")
                .within("item-0")
                .within("field")
                .click("btn", cx)
        })
        .unwrap();
        cx.run_until_parked();
        for _ in 0..downs {
            press(cx, handle, "down");
        }
        press(cx, handle, "enter");
    };
    // The WPF default of 2 minutes is kept as its own choice: Off, 1, 2, 5, 15, 30, 60. The first is Off.
    choose(cx, 1);
    assert_eq!(saved_settings(&settings).refresh_interval_secs(), None);
    // Now the standard six: Off, 1, 5, 15, 30, 60.
    choose(cx, 6);
    assert_eq!(saved_settings(&settings).refresh_interval_secs(), Some(3600));
    choose(cx, 3);
    assert_eq!(saved_settings(&settings).refresh_interval_secs(), Some(300));
}

#[gpui_kit::test]
fn an_account_added_by_keyboard_is_saved_with_its_key(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-add", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    add_openrouter(cx, handle, "Work", "sk-or-test");
    let saved = saved_settings(&settings);
    let record = saved
        .accounts()
        .iter()
        .find(|a| a.provider == "OpenRouter")
        .expect("saved");
    assert_eq!(record.label, "Work");
    assert_eq!(secret_of(cx, &record.id).as_deref(), Some("sk-or-test"));
    let text = std::fs::read_to_string(settings.0.join("settings.json")).unwrap();
    assert!(
        !text.contains("sk-or-test"),
        "the key is never written to settings.json"
    );
    let detail = label(
        cx,
        handle,
        Box::leak(format!("account-detail-{}", record.id).into_boxed_str()),
    );
    // The saved key wins even with OPENROUTER_API_KEY set (#186), and the detail says so. Never the key.
    assert_eq!(
        detail.as_deref(),
        Some(format!("API key · Saved in {}", codexbar_store::credentials::STORE_NAME).as_str())
    );
}

#[gpui_kit::test]
fn a_saved_key_wins_over_the_environment_variable_which_fills_in_when_none_is_saved(cx: &mut TestAppContext) {
    use codexbar_store::credentials::SecretSource;
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("keys-env", "{}");
    let _dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::default());
    cx.run_until_parked();
    cx.update(|cx| {
        SettingsHub::use_environment(cx, |name| {
            (name == "OPENROUTER_API_KEY").then(|| "sk-or-env".to_owned())
        })
    });
    let work = AccountRecord::new(names::OPENROUTER, "Work", AuthMethod::ApiKey);
    let side = AccountRecord::new(names::OPENROUTER, "Side", AuthMethod::ApiKey);
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.upsert(work.clone())?;
            settings.upsert(side.clone())
        })
    })
    .unwrap();
    cx.update(|cx| SettingsHub::global(cx).credentials().write(&work.id, "sk-or-saved"))
        .unwrap();
    let resolve =
        |cx: &mut TestAppContext, record: &AccountRecord| cx.update(|cx| SettingsHub::global(cx).secret_for(record));
    // Compared without printing: a failure must never put a secret in the test output.
    let (secret, source) = resolve(cx, &work);
    assert!(secret.as_deref() == Some("sk-or-saved"), "the saved key is used");
    assert!(matches!(source, SecretSource::CredentialManager), "{source:?}");
    let (secret, source) = resolve(cx, &side);
    assert!(
        secret.as_deref() == Some("sk-or-env"),
        "the variable stands in for the account with no key"
    );
    assert!(
        matches!(source, SecretSource::Environment("OPENROUTER_API_KEY")),
        "{source:?}"
    );
    // Forgetting the saved key returns the account to the variable.
    cx.update(|cx| SettingsHub::global(cx).credentials().delete(&work.id))
        .unwrap();
    let (secret, source) = resolve(cx, &work);
    assert!(secret.as_deref() == Some("sk-or-env"));
    assert!(matches!(source, SecretSource::Environment(_)), "{source:?}");
    // Without the variable, the account with no key has nothing.
    cx.update(|cx| SettingsHub::use_environment(cx, |_| None));
    assert!(matches!(resolve(cx, &side).1, SecretSource::Missing));
}

#[gpui_kit::test]
fn the_key_dialog_says_when_the_environment_variable_is_in_use(cx: &mut TestAppContext) {
    let settings = TempSettings::new("keys-env-dialog", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    cx.update(|cx| {
        SettingsHub::use_environment(cx, |name| {
            (name == "OPENROUTER_API_KEY").then(|| "sk-or-env".to_owned())
        })
    });
    click(cx, handle, "add-OpenRouter");
    let hint = label(cx, handle, "account-secret-hint").expect("the hint under the key field");
    assert_eq!(
        hint,
        format!(
            "OPENROUTER_API_KEY is set in the environment and is used while this account has no saved api key. \
             Saving one here, in {}, replaces it for this account.",
            codexbar_store::credentials::STORE_NAME
        )
    );
    assert!(!hint.contains("sk-or-env"), "never the value");
    press(cx, handle, "escape");
}

#[gpui_kit::test]
fn the_key_dialog_says_when_an_inherited_key_is_in_use(cx: &mut TestAppContext) {
    // A key moved from the file before any account existed belongs to the first account added (#74), even with the
    // variable set, and the dialog says an existing key is in use rather than naming the variable.
    let settings = TempSettings::new("keys-inherited-dialog", PLAINTEXT_KEY);
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    cx.update(|cx| {
        SettingsHub::use_environment(cx, |name| {
            (name == "OPENROUTER_API_KEY").then(|| "sk-or-env".to_owned())
        })
    });
    click(cx, handle, "add-OpenRouter");
    let hint = label(cx, handle, "account-secret-hint").expect("the hint under the key field");
    assert_eq!(
        hint,
        format!(
            "An existing api key is used for this account; one entered here replaces it, in {}.",
            codexbar_store::credentials::STORE_NAME
        )
    );
    assert!(!hint.contains("sk-or"), "never a key");
    press(cx, handle, "escape");
}

#[gpui_kit::test]
fn a_failing_store_never_falls_back_to_an_inherited_key(cx: &mut TestAppContext) {
    use codexbar_store::credentials::SecretSource;
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("keys-store-failing", "{}");
    let _dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::failing());
    cx.run_until_parked();
    let work = AccountRecord::new(names::OPENROUTER, "Work", AuthMethod::ApiKey);
    cx.update(|cx| SettingsHub::update(cx, |settings| settings.upsert(work.clone())))
        .unwrap();
    // Without the variable, the failure is reported; nothing is guessed.
    cx.update(|cx| SettingsHub::use_environment(cx, |_| None));
    let (secret, source) = cx.update(|cx| SettingsHub::global(cx).secret_for(&work));
    assert!(secret.is_none());
    assert!(matches!(source, SecretSource::StoreUnavailable(_)), "{source:?}");
    // With it, the variable still works while the store is down.
    cx.update(|cx| {
        SettingsHub::use_environment(cx, |name| {
            (name == "OPENROUTER_API_KEY").then(|| "sk-or-env".to_owned())
        })
    });
    let (secret, source) = cx.update(|cx| SettingsHub::global(cx).secret_for(&work));
    assert!(secret.as_deref() == Some("sk-or-env"));
    assert!(
        matches!(source, SecretSource::Environment("OPENROUTER_API_KEY")),
        "{source:?}"
    );
}

#[gpui_kit::test]
fn an_incomplete_chunked_secret_counts_as_none_not_as_its_header(cx: &mut TestAppContext) {
    use codexbar_store::credentials::SecretSource;
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("keys-chunk-header", "{}");
    let _dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::default());
    cx.run_until_parked();
    let go = AccountRecord::new(names::OPENCODE_GO, "Team", AuthMethod::BrowserSession);
    cx.update(|cx| SettingsHub::update(cx, |settings| settings.upsert(go.clone())))
        .unwrap();
    // A long cookie's header whose part entries are gone: not a secret, so nothing is sent or shown as saved.
    cx.update(|cx| {
        SettingsHub::global(cx)
            .credentials()
            .write(&go.id, "codexbar-parts:1:2")
    })
    .unwrap();
    cx.update(|cx| SettingsHub::use_environment(cx, |_| None));
    let (secret, source) = cx.update(|cx| SettingsHub::global(cx).secret_for(&go));
    assert!(secret.is_none(), "the header is never used as the cookie");
    assert!(matches!(source, SecretSource::Missing), "{source:?}");
}

#[gpui_kit::test]
fn the_key_dialog_says_the_variable_only_fills_in_when_nothing_is_saved(cx: &mut TestAppContext) {
    let settings = TempSettings::new("keys-no-env-dialog", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    cx.update(|cx| SettingsHub::use_environment(cx, |_| None));
    click(cx, handle, "add-OpenRouter");
    let hint = label(cx, handle, "account-secret-hint").expect("the hint under the key field");
    assert_eq!(
        hint,
        format!(
            "Saved in {}. The OPENROUTER_API_KEY environment variable is used only when none is saved.",
            codexbar_store::credentials::STORE_NAME
        )
    );
    press(cx, handle, "escape");
}

#[gpui_kit::test]
fn cancelling_the_account_dialog_saves_nothing(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-cancel", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    click(cx, handle, "add-OpenRouter");
    type_text(cx, handle, "Draft");
    press(cx, handle, "escape");
    assert!(!exists(cx, handle, "account-save"), "the dialog closed");
    assert!(saved_settings(&settings).accounts().is_empty());
}

#[gpui_kit::test]
fn accounts_can_be_renamed_disabled_and_removed_after_confirming(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-edit", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    add_openrouter(cx, handle, "Work", "sk-or-test");
    let id = saved_settings(&settings).accounts()[0].id.clone();

    click(cx, handle, format!("edit-{id}"));
    type_text(cx, handle, "Personal");
    click(cx, handle, "account-save");
    assert_eq!(saved_settings(&settings).accounts()[0].label, "Personal");
    assert_eq!(
        secret_of(cx, &id).as_deref(),
        Some("sk-or-test"),
        "a blank key keeps the saved one"
    );

    click(cx, handle, format!("enabled-{id}"));
    assert!(!saved_settings(&settings).accounts()[0].enabled);

    // Removing asks first: Escape keeps the account, Enter removes it and its key.
    click(cx, handle, format!("remove-{id}"));
    press(cx, handle, "escape");
    assert_eq!(saved_settings(&settings).accounts().len(), 1);
    click(cx, handle, format!("remove-{id}"));
    press(cx, handle, "enter");
    assert!(saved_settings(&settings).accounts().is_empty());
    assert_eq!(secret_of(cx, &id), None);
}

#[gpui_kit::test]
fn reset_accounts_asks_first_then_removes_accounts_and_keys(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-reset", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    add_openrouter(cx, handle, "Work", "sk-one");
    add_openrouter(cx, handle, "Team", "sk-two");
    let ids: Vec<String> = saved_settings(&settings)
        .accounts()
        .iter()
        .map(|a| a.id.clone())
        .collect();
    assert_eq!(ids.len(), 2);
    // Reset is the last group on the Accounts page, after one per provider; its sidebar entry scrolls it into view.
    let reset_entry = format!("0-1-{}", crate::catalog::PROVIDERS.len());
    let show_reset = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.within("settings-sidebar").click(reset_entry.clone(), cx)
        })
        .unwrap();
        cx.run_until_parked();
    };
    show_reset(cx);
    click(cx, handle, "reset-accounts");
    press(cx, handle, "escape");
    assert_eq!(saved_settings(&settings).accounts().len(), 2, "cancelled");
    show_reset(cx);
    click(cx, handle, "reset-accounts");
    press(cx, handle, "enter");
    assert!(saved_settings(&settings).accounts().is_empty());
    for id in ids {
        assert_eq!(secret_of(cx, &id), None);
    }
}

#[gpui_kit::test]
fn secure_store_failures_are_shown_and_nothing_is_saved_without_its_key(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-store-fail", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::failing(), 1);
    add_openrouter(cx, handle, "Work", "sk-secret-value");
    let error = label(cx, handle, "account-error").expect("the dialog says why");
    assert_eq!(
        error,
        codexbar_store::credentials::CredentialError { code: 5 }.to_string()
    );
    assert!(!error.contains("sk-secret-value"));
    assert!(exists(cx, handle, "account-save"), "the dialog stays open");
    assert!(
        saved_settings(&settings).accounts().is_empty(),
        "no account without its key"
    );
}

// A key saved before a settings save that is then refused is put back (#320).

/// A store that saves the first `writes` secrets, then refuses every write and delete, so putting a key back fails.
struct FailsAfter {
    inner: MemoryCredentialStore,
    writes: std::sync::atomic::AtomicUsize,
}

impl FailsAfter {
    fn new(writes: usize) -> Self {
        Self {
            inner: MemoryCredentialStore::default(),
            writes: std::sync::atomic::AtomicUsize::new(writes),
        }
    }
}

impl CredentialStore for FailsAfter {
    fn read(&self, account_id: &str) -> Result<Option<String>, CredentialError> {
        self.inner.read(account_id)
    }

    fn write(&self, account_id: &str, secret: &str) -> Result<(), CredentialError> {
        use std::sync::atomic::Ordering;
        self.writes
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
            .map_err(|_| CredentialError { code: 5 })?;
        self.inner.write(account_id, secret)
    }

    fn delete(&self, _: &str) -> Result<(), CredentialError> {
        Err(CredentialError { code: 5 })
    }
}

/// A store that records every id written, so a test can see what a refused save left behind. Clones share it.
#[derive(Clone, Default)]
struct RecordingStore {
    inner: Arc<MemoryCredentialStore>,
    written: Arc<std::sync::Mutex<Vec<String>>>,
}

impl CredentialStore for RecordingStore {
    fn read(&self, account_id: &str) -> Result<Option<String>, CredentialError> {
        self.inner.read(account_id)
    }

    fn write(&self, account_id: &str, secret: &str) -> Result<(), CredentialError> {
        self.written.lock().unwrap().push(account_id.to_owned());
        self.inner.write(account_id, secret)
    }

    fn delete(&self, account_id: &str) -> Result<(), CredentialError> {
        self.inner.delete(account_id)
    }
}

/// Opens an account's dialog, clears its name or types a new one, enters `key` and presses Save.
fn edit_openrouter(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &str, name: Option<&str>, key: &str) {
    click(cx, handle, format!("edit-{id}"));
    match name {
        Some(name) => type_text(cx, handle, name),
        None => press(cx, handle, "backspace"),
    }
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    type_text(cx, handle, key);
    click(cx, handle, "account-save");
}

/// Holds the shared settings write lock, as a second CodexBar saving settings does, until dropped.
fn hold_settings_lock(settings: &TempSettings) -> std::fs::File {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(0);
    }
    let file = options.open(settings.0.join("settings.write.lock")).unwrap();
    #[cfg(not(windows))]
    file.try_lock().unwrap();
    file
}

#[gpui_kit::test]
fn a_refused_edit_keeps_the_accounts_saved_key(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-refused-key", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    add_openrouter(cx, handle, "Work", "sk-old");
    let id = saved_settings(&settings).accounts()[0].id.clone();
    let before = std::fs::read(settings.0.join("settings.json")).unwrap();

    // Without a new key there is nothing to put back.
    edit_openrouter(cx, handle, &id, None, "");
    assert_eq!(
        label(cx, handle, "account-error").as_deref(),
        Some("Every account needs a name.")
    );
    assert_eq!(secret_of(cx, &id).as_deref(), Some("sk-old"));
    press(cx, handle, "escape");

    // A blank name is refused after the key was written: the old key is put back.
    edit_openrouter(cx, handle, &id, None, "sk-new");
    assert_eq!(
        label(cx, handle, "account-error").as_deref(),
        Some("Every account needs a name.")
    );
    assert!(exists(cx, handle, "account-save"), "the dialog stays open");
    assert_eq!(std::fs::read(settings.0.join("settings.json")).unwrap(), before);
    assert_eq!(secret_of(cx, &id).as_deref(), Some("sk-old"));
    press(cx, handle, "escape");
    assert_eq!(secret_of(cx, &id).as_deref(), Some("sk-old"), "cancelling keeps it");

    // Another CodexBar holding the settings lock refuses the save too.
    let held = hold_settings_lock(&settings);
    edit_openrouter(cx, handle, &id, Some("Personal"), "sk-new");
    assert_eq!(
        label(cx, handle, "account-error").as_deref(),
        Some("Another CodexBar window is saving settings. Try again in a moment.")
    );
    assert_eq!(saved_settings(&settings).accounts()[0].label, "Work");
    assert_eq!(secret_of(cx, &id).as_deref(), Some("sk-old"));
    press(cx, handle, "escape");
    drop(held);

    // Once the save goes through, the new key is the one saved.
    edit_openrouter(cx, handle, &id, Some("Personal"), "sk-new");
    assert_eq!(saved_settings(&settings).accounts()[0].label, "Personal");
    assert_eq!(secret_of(cx, &id).as_deref(), Some("sk-new"));
}

#[gpui_kit::test]
fn a_refused_new_account_leaves_no_key_behind(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-refused-new", "{}");
    let store = RecordingStore::default();
    let handle = open_settings_page(cx, &settings, store.clone(), 1);
    click(cx, handle, "add-OpenRouter");
    press(cx, handle, "backspace");
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    type_text(cx, handle, "sk-abandoned");
    click(cx, handle, "account-save");
    assert_eq!(
        label(cx, handle, "account-error").as_deref(),
        Some("Every account needs a name.")
    );
    press(cx, handle, "escape");
    assert!(saved_settings(&settings).accounts().is_empty());
    let written = store.written.lock().unwrap().clone();
    assert!(!written.is_empty(), "the key was written before the refusal");
    for id in written {
        assert_eq!(store.inner.read(&id).unwrap(), None, "nothing is left under {id}");
    }
}

#[gpui_kit::test]
fn a_key_that_cannot_be_put_back_is_reported(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-restore-fails", "{}");
    // The first key and the edit's key are saved; putting the first one back is refused.
    let handle = open_settings_page(cx, &settings, FailsAfter::new(2), 1);
    add_openrouter(cx, handle, "Work", "sk-old");
    let id = saved_settings(&settings).accounts()[0].id.clone();
    edit_openrouter(cx, handle, &id, None, "sk-new");
    let store_error = CredentialError { code: 5 }.to_string();
    assert_eq!(
        label(cx, handle, "account-error"),
        Some(format!(
            "Every account needs a name. The new key is still saved, and the previous one couldn't be put back: \
             {store_error}"
        ))
    );
    assert_eq!(
        secret_of(cx, &id).as_deref(),
        Some("sk-new"),
        "the message says what is saved"
    );
}

#[gpui_kit::test]
fn a_new_accounts_key_that_cannot_be_removed_is_reported(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-remove-fails", "{}");
    let handle = open_settings_page(cx, &settings, FailsAfter::new(1), 1);
    click(cx, handle, "add-OpenRouter");
    press(cx, handle, "backspace");
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    type_text(cx, handle, "sk-abandoned");
    click(cx, handle, "account-save");
    let store_error = CredentialError { code: 5 }.to_string();
    assert_eq!(
        label(cx, handle, "account-error"),
        Some(format!(
            "Every account needs a name. The key is still saved in {} and couldn't be removed: {store_error}",
            codexbar_store::credentials::STORE_SHORT_NAME
        ))
    );
}

/// A store where another writer saves `theirs` for an account right after this one saves `mine` there.
struct ReplacedMeanwhile {
    inner: MemoryCredentialStore,
    mine: &'static str,
    theirs: &'static str,
}

impl CredentialStore for ReplacedMeanwhile {
    fn read(&self, account_id: &str) -> Result<Option<String>, CredentialError> {
        self.inner.read(account_id)
    }

    fn write(&self, account_id: &str, secret: &str) -> Result<(), CredentialError> {
        let secret = if secret == self.mine { self.theirs } else { secret };
        self.inner.write(account_id, secret)
    }

    fn delete(&self, account_id: &str) -> Result<(), CredentialError> {
        self.inner.delete(account_id)
    }
}

#[gpui_kit::test]
fn a_key_another_writer_saved_meanwhile_is_not_rolled_back(cx: &mut TestAppContext) {
    let settings = TempSettings::new("settings-refused-newer", "{}");
    let store = ReplacedMeanwhile {
        inner: MemoryCredentialStore::default(),
        mine: "sk-mine",
        theirs: "sk-theirs",
    };
    let handle = open_settings_page(cx, &settings, store, 1);
    add_openrouter(cx, handle, "Work", "sk-old");
    let id = saved_settings(&settings).accounts()[0].id.clone();
    edit_openrouter(cx, handle, &id, None, "sk-mine");
    assert_eq!(
        label(cx, handle, "account-error").as_deref(),
        Some("Every account needs a name.")
    );
    assert_eq!(
        secret_of(cx, &id).as_deref(),
        Some("sk-theirs"),
        "the newer key is left alone"
    );
}

#[gpui_kit::test]
fn a_refused_cookie_leaves_a_signed_out_opencode_account_without_one(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-refused-cookie-signed-out",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC" } ] }"#,
    );
    let handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    let held = hold_settings_lock(&settings);
    click(cx, handle, "edit-oc-1");
    choose_browser_session(cx, handle);
    press(cx, handle, "tab");
    type_text(cx, handle, "Fe26.2**new-cookie");
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("Another CodexBar window is saving settings. Try again in a moment.")
    );
    drop(held);
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "oc-1"));
    assert_eq!(stored.unwrap(), None, "the signed-out account keeps no cookie");
}

#[gpui_kit::test]
fn a_refused_cookie_gives_an_opencode_account_its_sign_in_back(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-refused-cookie",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC", "externalAccountId": "usr_1" } ] }"#,
    );
    let handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    let sign_in = opencode_fixture::credential("wrk_01ABC", "usr_1").to_secret();
    cx.update(|cx| {
        codexbar_store::credentials::write_long(SettingsHub::global(cx).credentials().as_ref(), "oc-1", &sign_in)
    })
    .unwrap();
    let held = hold_settings_lock(&settings);
    click(cx, handle, "edit-oc-1");
    choose_browser_session(cx, handle);
    press(cx, handle, "tab");
    type_text(cx, handle, "Fe26.2**new-cookie");
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("Another CodexBar window is saving settings. Try again in a moment.")
    );
    drop(held);
    assert_eq!(
        saved_settings(&settings).accounts()[0].method,
        codexbar_store::settings::AuthMethod::OAuth
    );
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "oc-1"));
    assert_eq!(
        stored.unwrap().as_deref(),
        Some(sign_in.as_str()),
        "the OAuth sign-in is back"
    );
}

/// A provider that returns fixed accounts, such as a provider's real parser output.
struct FixedProvider(Vec<AccountSnapshot>);

impl UsageProvider for FixedProvider {
    fn name(&self) -> &'static str {
        "Claude"
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        Ok(self.0.clone())
    }
}

#[gpui_kit::test]
fn every_claude_limit_and_credit_shows_on_the_dashboard(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-extra", "{}");
    std::fs::write(settings.0.join("dashboard.json"), ALERTS_ON).unwrap();
    let now = chrono::Utc::now();
    let resets = (now + chrono::Duration::days(3)).to_rfc3339();
    let payload = format!(
        r#"{{"limits":[
            {{"kind":"session","percent":10,"resets_at":"{resets}"}},
            {{"kind":"weekly_all","percent":20,"resets_at":"{resets}"}},
            {{"kind":"weekly_scoped","percent":30,"resets_at":"{resets}","scope":{{"model":{{"display_name":"Fable"}}}}}}],
          "spend":{{"enabled":true,"used":{{"amount_minor":5760,"currency":"SGD","exponent":2}},
            "limit":{{"amount_minor":6000,"currency":"SGD","exponent":2}},
            "balance":{{"amount_minor":10000,"currency":"SGD","exponent":2}}}}}}"#
    );
    let account = codexbar_providers::claude::parse_usage(&payload, Some("max"), now).unwrap();
    let _dashboard = open_live_fixed(cx, &settings, vec![Arc::new(FixedProvider(vec![account]))]);
    cx.run_until_parked();
    // Every metric is listed with its value; windows also with their reset.
    let listed: Vec<String> = (0..5usize)
        .map(|ix| label_of(cx, ("account-metric", ix)).unwrap_or_default())
        .collect();
    assert!(listed[0].starts_with("5-hour window: 10%, resets in "), "{listed:?}");
    assert!(listed[1].starts_with("Weekly: 20%, resets in "), "{listed:?}");
    assert!(listed[2].starts_with("Weekly Fable: 30%, resets in "), "{listed:?}");
    assert_eq!(listed[3], "Extra usage: S$57.60 of S$60.00, S$2.40 left to the limit");
    assert_eq!(listed[4], "Credit balance: S$100.00 left");
    // The credits near their cap are what raised the status, and the alert says so in the account's currency.
    let strongest = label_of(cx, "alert-strongest").expect("an alert is shown");
    assert!(
        strongest.starts_with("Limit soon: Extra usage. S$57.60 of S$60.00"),
        "{strongest}"
    );
}

#[gpui_kit::test]
fn removing_an_account_deletes_its_history_and_preferences(cx: &mut TestAppContext) {
    use codexbar_store::summary::Point;
    let settings = TempSettings::new("remove-history", "{}");
    let dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::default());
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(DashboardView::Settings, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1", cx)
    })
    .unwrap();
    cx.run_until_parked();
    add_openrouter(cx, handle, "Work", "sk-or-test");
    let id = saved_settings(&settings).accounts()[0].id.clone();

    // The account has history, a hidden-history choice and a group; another account (Codex, which keeps showing
    // through its own sign-in) has history too.
    let now = chrono::Utc::now();
    let history = cx.update(|cx| dashboard.read(cx).history());
    {
        let mut store = history.lock().unwrap();
        store.insert_points(&id, "credits", &[Point::new(now - chrono::Duration::hours(1), 12.0)]);
        store.insert_points(
            "codex-chatgpt",
            "weekly",
            &[Point::new(now - chrono::Duration::hours(1), 0.4)],
        );
    }
    cx.update(|cx| {
        crate::prefs_hub::PrefsHub::set(cx, &id, false);
        crate::prefs_hub::PrefsHub::update_layout(cx, |layout| {
            let work = layout.create_group("Work")?;
            layout.assign(&id, Some(&work))
        })
        .unwrap();
    });

    click(cx, handle, format!("remove-{id}"));
    press(cx, handle, "enter");
    assert!(saved_settings(&settings).accounts().is_empty());

    let since = now - chrono::Duration::days(1);
    let store = history.lock().unwrap();
    assert!(
        store.points(&id, "credits", since, now).is_empty(),
        "its history is deleted"
    );
    assert_eq!(
        store.points("codex-chatgpt", "weekly", since, now).len(),
        1,
        "others are kept"
    );
    drop(store);
    let prefs = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert!(prefs.shows_history(&id));
    assert_eq!(prefs.layout().group_of(&id), None);
}

fn history_points(cx: &mut TestAppContext, dashboard: &Entity<Dashboard>, id: &str, metric: &str) -> usize {
    let history = cx.update(|cx| dashboard.read(cx).history());
    let now = chrono::Utc::now();
    let store = history.lock().unwrap();
    store
        .points(
            id,
            metric,
            now - chrono::Duration::days(1),
            now + chrono::Duration::minutes(1),
        )
        .len()
}

#[gpui_kit::test]
fn a_refresh_after_removal_does_not_bring_the_account_or_its_history_back(cx: &mut TestAppContext) {
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("remove-stale", "{}");
    let record = AccountRecord::new(names::OPENROUTER, "Work", AuthMethod::ApiKey);
    let id: &'static str = Box::leak(record.id.clone().into_boxed_str());
    // The provider keeps answering for the account, like a fetch that started before it was removed.
    let provider = FakeProvider::for_account(Provider::OpenRouter, id, Some(0.5));
    let dashboard = open_live(cx, &settings, vec![provider]);
    cx.update(|cx| SettingsHub::update(cx, |settings| settings.upsert(record.clone())))
        .unwrap();
    refresh(cx, &dashboard);
    assert!(shown_ids(cx, &dashboard).contains(&id.to_owned()));
    assert_eq!(history_points(cx, &dashboard, id, "weekly"), 1);

    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.remove(id);
            Ok(())
        })
    })
    .unwrap();
    cx.run_until_parked();
    refresh(cx, &dashboard);
    assert!(!shown_ids(cx, &dashboard).contains(&id.to_owned()), "not shown again");
    assert_eq!(
        history_points(cx, &dashboard, id, "weekly"),
        0,
        "and its history stays deleted"
    );
}

#[gpui_kit::test]
fn copilot_history_is_kept_while_discovery_still_shows_the_account(cx: &mut TestAppContext) {
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("remove-copilot", "{}");
    let dashboard = open_live(cx, &settings, vec![]);
    cx.run_until_parked();
    let mut alice = AccountRecord::new(names::COPILOT, "Alice", AuthMethod::CommandLine);
    alice.external_id = Some("alice".into());
    let mut bob = AccountRecord::new(names::COPILOT, "Bob", AuthMethod::CommandLine);
    bob.external_id = Some("bob".into());
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.upsert(alice.clone())?;
            settings.upsert(bob.clone())
        })
    })
    .unwrap();
    cx.run_until_parked();
    let history = cx.update(|cx| dashboard.read(cx).history());
    let now = chrono::Utc::now();
    for user in ["copilot-alice", "copilot-bob"] {
        history.lock().unwrap().insert_points(
            user,
            "premium-requests",
            &[codexbar_store::summary::Point::new(
                now - chrono::Duration::hours(1),
                0.3,
            )],
        );
    }
    // Clearing Alice's username makes Copilot show every signed-in account again: nothing is deleted.
    alice.external_id = None;
    cx.update(|cx| SettingsHub::update(cx, |settings| settings.upsert(alice.clone())))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(history_points(cx, &dashboard, "copilot-bob", "premium-requests"), 1);
    // Back to usernames only, then Bob is removed: only his history goes.
    alice.external_id = Some("alice".into());
    cx.update(|cx| SettingsHub::update(cx, |settings| settings.upsert(alice.clone())))
        .unwrap();
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.remove(&bob.id);
            Ok(())
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(history_points(cx, &dashboard, "copilot-bob", "premium-requests"), 0);
    assert_eq!(history_points(cx, &dashboard, "copilot-alice", "premium-requests"), 1);
}

const PLAINTEXT_KEY: &str = r#"{
    "accountConfigurationVersion": 1,
    "accounts": [],
    "providers": { "OpenRouter": { "enabled": true, "apiKey": "sk-or-plaintext" } }
}"#;

#[gpui_kit::test]
fn plaintext_keys_move_to_credential_manager_at_start(cx: &mut TestAppContext) {
    let settings = TempSettings::new("keys-move", PLAINTEXT_KEY);
    let _dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::default());
    cx.run_until_parked();
    let text = std::fs::read_to_string(settings.0.join("settings.json")).unwrap();
    assert!(!text.contains("sk-or-plaintext"), "the file no longer holds the key");
    let implicit = codexbar_store::settings::legacy_id("OpenRouter", "");
    assert_eq!(secret_of(cx, &implicit).as_deref(), Some("sk-or-plaintext"));
    assert_eq!(cx.update(|cx| SettingsHub::global(cx).notice()), None);
}

#[gpui_kit::test]
fn a_key_that_cannot_move_stays_usable_and_says_so(cx: &mut TestAppContext) {
    let settings = TempSettings::new("keys-stay", PLAINTEXT_KEY);
    let _dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::failing());
    cx.run_until_parked();
    let text = std::fs::read_to_string(settings.0.join("settings.json")).unwrap();
    assert!(text.contains("sk-or-plaintext"), "kept until it can move");
    let notice = cx.update(|cx| SettingsHub::global(cx).notice()).expect("a notice");
    assert_eq!(
        notice.as_ref(),
        format!(
            "Keys for OpenRouter are still in the settings file: {} CodexBar tries again at the next start.",
            codexbar_store::credentials::CredentialError { code: 5 }
        )
    );
    assert!(!notice.contains("sk-or"), "never the key itself");
}

#[gpui_kit::test]
fn a_moved_key_still_works_after_the_first_account_is_added(cx: &mut TestAppContext) {
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("keys-first-account", PLAINTEXT_KEY);
    let _dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::default());
    cx.run_until_parked();
    // The key moved under the implicit account; now the first explicit account is added without a key.
    let record = AccountRecord::new(names::OPENROUTER, "Work", AuthMethod::ApiKey);
    cx.update(|cx| SettingsHub::update(cx, |settings| settings.upsert(record.clone())))
        .unwrap();
    // The moved key is a saved key, so it beats OPENROUTER_API_KEY too (#186).
    cx.update(|cx| {
        SettingsHub::use_environment(cx, |name| {
            (name == "OPENROUTER_API_KEY").then(|| "sk-or-env".to_owned())
        })
    });
    let (secret, source) = cx.update(|cx| SettingsHub::global(cx).secret_for(&record));
    // Compared without printing: a failure must never put a secret in the test output.
    assert!(secret.as_deref() == Some("sk-or-plaintext"), "the moved key is found");
    assert!(matches!(
        source,
        codexbar_store::credentials::SecretSource::CredentialManager
    ));
}

#[gpui_kit::test]
fn removing_the_first_account_also_deletes_the_moved_key(cx: &mut TestAppContext) {
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("keys-remove-first", PLAINTEXT_KEY);
    let dashboard = open_live_with(cx, &settings, vec![], MemoryCredentialStore::default());
    cx.run_until_parked();
    let implicit = codexbar_store::settings::legacy_id(names::OPENROUTER, "");
    assert!(secret_of(cx, &implicit).is_some(), "moved under the implicit account");
    let record = AccountRecord::new(names::OPENROUTER, "Work", AuthMethod::ApiKey);
    cx.update(|cx| SettingsHub::update(cx, |settings| settings.upsert(record.clone())))
        .unwrap();
    let handle = cx.windows()[0];
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(DashboardView::Settings, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1", cx)
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, format!("remove-{}", record.id));
    press(cx, handle, "enter");
    assert!(saved_settings(&settings).accounts().is_empty());
    assert!(
        secret_of(cx, &implicit).is_none(),
        "the provider doesn't go on signing in with it"
    );
}

#[gpui_kit::test]
fn the_appearance_choice_applies_at_once_and_is_saved(cx: &mut TestAppContext) {
    use crate::theme::{Appearance, applied, apply_with};
    use gpui_kit::component::ActiveTheme as _;
    let settings = TempSettings::new("appearance", "{}");
    let dashboard = open_live(cx, &settings, vec![]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.show_view(DashboardView::Settings, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    // Appearance is the fifth page: General, Accounts, Alerts, Groups, Appearance.
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-4", cx)
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window
            .within("group-0")
            .within("item-0")
            .within("field")
            .click("btn", cx)
    })
    .unwrap();
    cx.run_until_parked();
    // System, Light, Dark: the second is Light.
    press(cx, handle, "down");
    press(cx, handle, "down");
    press(cx, handle, "enter");
    assert_eq!(cx.update(|cx| applied(cx)).unwrap().theme, "CodexBar Light");
    assert!(!cx.update(|cx| cx.theme().is_dark()));
    let saved = codexbar_store::prefs::DashboardPrefs::load(&settings.0);
    assert_eq!(saved.appearance(), Some("light"));

    // System follows Windows' app mode.
    cx.update(|cx| apply_with(cx, Appearance::System, true, None));
    assert_eq!(cx.update(|cx| applied(cx)).unwrap().theme, "CodexBar Dark");
    cx.update(|cx| apply_with(cx, Appearance::System, false, None));
    assert_eq!(cx.update(|cx| applied(cx)).unwrap().theme, "CodexBar Light");
}

#[gpui_kit::test]
fn windows_high_contrast_overrides_the_choice_and_hands_back(cx: &mut TestAppContext) {
    use crate::theme::{Appearance, SystemColors, applied, apply_with};
    use gpui_kit::component::ActiveTheme as _;
    let settings = TempSettings::new("appearance-hc", "{}");
    let _dashboard = open_live(cx, &settings, vec![]);
    cx.run_until_parked();
    let scheme = SystemColors {
        window: "#000000".into(),
        text: "#FFFFFF".into(),
        highlight: "#1AEBFF".into(),
        highlight_text: "#000000".into(),
        disabled_text: "#3FF23F".into(),
        hotlight: "#FFFF00".into(),
    };
    cx.update(|cx| apply_with(cx, Appearance::Light, false, Some(scheme.clone())));
    let shown = cx.update(|cx| applied(cx)).unwrap();
    assert!(shown.high_contrast);
    assert_eq!(shown.theme, "CodexBar High Contrast");
    let (background, primary) = cx.update(|cx| (cx.theme().background, cx.theme().primary));
    assert_eq!(background, gpui_kit::rgb(0x000000).into());
    assert_eq!(primary, gpui_kit::rgb(0x1AEBFF).into());
    // High contrast off again: back to the user's choice.
    cx.update(|cx| apply_with(cx, Appearance::Light, false, None));
    assert_eq!(cx.update(|cx| applied(cx)).unwrap().theme, "CodexBar Light");
}

#[gpui_kit::test]
fn changing_themes_keeps_the_zoom_and_follows_a_new_contrast_scheme(cx: &mut TestAppContext) {
    use crate::theme::{Appearance, SystemColors, apply_with};
    use gpui_kit::component::ActiveTheme as _;
    let settings = TempSettings::new("appearance-zoom", r#"{ "zoomLevel": 1.5 }"#);
    let _dashboard = open_live(cx, &settings, vec![]);
    cx.run_until_parked();
    let zoomed = cx.update(|cx| cx.theme().font_size);
    assert_eq!(zoomed, gpui_kit::px(24.0), "150% of 16");
    cx.update(|cx| apply_with(cx, Appearance::Light, false, None));
    assert_eq!(
        cx.update(|cx| cx.theme().font_size),
        zoomed,
        "a theme change keeps the zoom"
    );

    let black = SystemColors {
        window: "#000000".into(),
        text: "#FFFFFF".into(),
        highlight: "#1AEBFF".into(),
        highlight_text: "#000000".into(),
        disabled_text: "#3FF23F".into(),
        hotlight: "#FFFF00".into(),
    };
    let white = SystemColors {
        window: "#FFFFFF".into(),
        text: "#000000".into(),
        highlight: "#37006E".into(),
        highlight_text: "#FFFFFF".into(),
        disabled_text: "#600000".into(),
        hotlight: "#00009F".into(),
    };
    cx.update(|cx| apply_with(cx, Appearance::Light, false, Some(black)));
    assert_eq!(cx.update(|cx| cx.theme().background), gpui_kit::rgb(0x000000).into());
    // The user switches high-contrast schemes while CodexBar runs.
    cx.update(|cx| apply_with(cx, Appearance::Light, false, Some(white)));
    assert_eq!(cx.update(|cx| cx.theme().background), gpui_kit::rgb(0xFFFFFF).into());
    assert_eq!(cx.update(|cx| cx.theme().primary), gpui_kit::rgb(0x37006E).into());
    assert_eq!(cx.update(|cx| cx.theme().font_size), zoomed);
}

#[gpui_kit::test]
fn accounts_carry_a_provider_badge_named_for_screen_readers(cx: &mut TestAppContext) {
    let settings = TempSettings::new("brand-badges", "{}");
    let _dashboard = open_live(
        cx,
        &settings,
        vec![FakeProvider::new(Provider::Claude, "claude-1", Some(0.3))],
    );
    cx.run_until_parked();
    // In the table row and the focused account's heading.
    assert_eq!(label_of(cx, "provider-badge-claude-1").as_deref(), Some("Claude"));
    assert_eq!(label_of(cx, "provider-badge-focused").as_deref(), Some("Claude"));
}

#[gpui_kit::test]
fn the_keyboard_starts_on_the_view_tabs_and_tab_cycles_through_the_usage_view(cx: &mut TestAppContext) {
    let settings = TempSettings::new("tab-order", "{}");
    let _dashboard = open_live(
        cx,
        &settings,
        vec![FakeProvider::new(Provider::Claude, "claude-1", Some(0.3))],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    let focused = |cx: &mut TestAppContext, id: gpui_kit::ElementId| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find(id).and_then(|found| found.focused()) == Some(true)
        })
        .unwrap()
    };
    // Focus starts on the selected view tab, so the first key press does something.
    assert!(focused(cx, ("view-tab", 0usize).into()));
    let order: [gpui_kit::ElementId; 8] = [
        "refresh".into(),
        ("order-mode", 0usize).into(),
        ("order-mode", 1usize).into(),
        "group-menu".into(),
        // Each focus card's menu (#218).
        ("focus-card-menu", 0usize).into(),
        ("focus-card-menu", 1usize).into(),
        // The gauge ring's size slider (#219).
        "ring-size".into(),
        ("focus-card-menu", 2usize).into(),
    ];
    for (step, id) in order.iter().enumerate() {
        press(cx, handle, "tab");
        // After the Order toggle, Tab stops on the table (its arrow keys pick rows), and the next Tab leaves it.
        if step == 3 {
            assert!(!focused(cx, id.clone()), "the table takes one stop");
            press(cx, handle, "tab");
        }
        assert!(focused(cx, id.clone()), "step {step}: {id:?}");
    }
    // And back around: the table no longer traps Tab.
    press(cx, handle, "tab");
    assert!(focused(cx, ("view-tab", 0usize).into()));
    press(cx, handle, "shift-tab");
    assert!(
        focused(cx, ("focus-card-menu", 2usize).into()),
        "Shift+Tab goes back the same way"
    );
    // A focus card's menu opens from the keyboard (#218).
    press(cx, handle, "enter");
    let opened = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("popup-menu").is_some()
        })
        .unwrap();
    assert!(opened, "Enter opens the card's menu");
}

#[gpui_kit::test]
fn sign_in_tokens_are_kept_in_and_replaced_through_credential_manager(cx: &mut TestAppContext) {
    use codexbar_providers::oauth::TokenSet;
    let settings = TempSettings::new("oauth-tokens", "{}");
    let _dashboard = open_live(cx, &settings, vec![]);
    cx.run_until_parked();
    let first = TokenSet {
        access_token: "at-1".into(),
        refresh_token: Some("rt-1".into()),
        expires_at: None,
    };
    let renewed = TokenSet {
        access_token: "at-2".into(),
        refresh_token: Some("rt-1".into()),
        expires_at: None,
    };
    cx.update(|cx| SettingsHub::global(cx).save_tokens("acct", &first))
        .unwrap();
    cx.update(|cx| SettingsHub::global(cx).save_tokens("acct", &renewed))
        .unwrap();
    let stored = cx.update(|cx| SettingsHub::global(cx).tokens_for("acct")).unwrap();
    assert!(stored == Some(renewed), "the renewal replaced the first tokens");
    // Long tokens (JWTs) are split across credentials and read back whole.
    let long = TokenSet {
        access_token: "j".repeat(3000),
        refresh_token: Some("r".repeat(2000)),
        expires_at: None,
    };
    cx.update(|cx| SettingsHub::global(cx).save_tokens("acct", &long))
        .unwrap();
    let stored = cx.update(|cx| SettingsHub::global(cx).tokens_for("acct")).unwrap();
    assert!(stored == Some(long), "long tokens round-trip");
    // Removing the account's secret removes every part.
    cx.update(|cx| codexbar_store::credentials::delete_long(SettingsHub::global(cx).credentials().as_ref(), "acct"))
        .unwrap();
    assert!(
        cx.update(|cx| SettingsHub::global(cx).tokens_for("acct"))
            .unwrap()
            .is_none()
    );
    assert!(secret_of(cx, "acct#part1.0").is_none() && secret_of(cx, "acct#part2.0").is_none());
    // Nothing goes to the settings file.
    let text = std::fs::read_to_string(settings.0.join("settings.json")).unwrap_or_default();
    assert!(!text.contains("at-2") && !text.contains("rt-1"));
}

/// A Cursor-like provider that knows which account it's signed in to, and whose fetch hasn't returned yet.
struct SignedInCursor(AccountId);

impl UsageProvider for SignedInCursor {
    fn name(&self) -> &'static str {
        "Cursor"
    }

    fn fetch(&self, _: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        Err(ProviderError::Network)
    }

    fn signed_in_account(&self) -> Option<AccountId> {
        Some(self.0.clone())
    }
}

#[gpui_kit::test]
fn a_saved_cursor_account_is_not_restored_after_a_switch(cx: &mut TestAppContext) {
    let settings = TempSettings::new("cursor-switch-restore", "{}");
    let saved = |id: &str, provider| AccountSnapshot::new(AccountId::new(id), provider, Vec::new(), chrono::Utc::now());
    codexbar_store::snapshots::save_snapshots(
        &settings.0,
        &[
            saved("cursor-aaaaaaaaaaaa", Provider::Cursor),
            saved("claude-1", Provider::Claude),
        ],
    )
    .unwrap();
    // The Cursor app is now signed in to another account.
    let dashboard = open_live_dyn(
        cx,
        &settings,
        vec![
            Arc::new(SignedInCursor(AccountId::new("cursor-bbbbbbbbbbbb"))),
            FakeProvider::new(Provider::Claude, "claude-1", Some(0.4)),
        ],
        MemoryCredentialStore::default(),
    );
    let shown = ids(cx, &dashboard);
    assert!(
        shown.contains(&"claude-1".to_owned()),
        "other saved accounts are restored: {shown:?}"
    );
    assert!(
        !shown.contains(&"cursor-aaaaaaaaaaaa".to_owned()),
        "the previous Cursor account isn't shown: {shown:?}"
    );
}

// Codex accounts CodexBar signs in (#78): browser sign-in, failure, cancellation, sign-out and removal, with a fake
// standing in for the Codex CLI, so no test starts Codex or a browser.

mod codex_fixture {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use codexbar_providers::codex_app_server::AppServerError;

    use crate::codex_sign_in::{PendingSignIn, SignInService};

    /// How a fake sign-in ends.
    #[derive(Clone, Default)]
    pub enum Outcome {
        /// Writes a sign-in for this user and email to the home.
        SignsIn(&'static str, &'static str),
        /// Fails with Codex's message.
        Fails(&'static str),
        /// Still waiting for the browser: the dialog stays open until it is closed.
        #[default]
        Waits,
    }

    #[derive(Default)]
    pub struct State {
        pub outcome: Mutex<Outcome>,
        pub begun: Mutex<Vec<PathBuf>>,
        pub signed_out: Mutex<Vec<PathBuf>>,
        pub cancel: Mutex<Option<Arc<AtomicBool>>>,
    }

    #[derive(Default, Clone)]
    pub struct FakeCodexSignIn(pub Arc<State>);

    impl FakeCodexSignIn {
        pub fn new(outcome: Outcome) -> Self {
            let fake = Self::default();
            *fake.0.outcome.lock().unwrap() = outcome;
            fake
        }
    }

    impl SignInService for FakeCodexSignIn {
        fn begin(&self, home: &Path, _: &AtomicBool) -> Result<Box<dyn PendingSignIn>, AppServerError> {
            self.0.begun.lock().unwrap().push(home.to_owned());
            Ok(Box::new(Pending {
                state: self.0.clone(),
                home: home.to_owned(),
            }))
        }

        fn sign_out(&self, home: &Path) -> Result<(), AppServerError> {
            self.0.signed_out.lock().unwrap().push(home.to_owned());
            let _ = std::fs::remove_file(home.join("auth.json"));
            Ok(())
        }
    }

    struct Pending {
        state: Arc<State>,
        home: PathBuf,
    }

    impl PendingSignIn for Pending {
        fn url(&self) -> String {
            "https://auth.example/start".to_owned()
        }

        fn finish(self: Box<Self>, _: Duration, cancel: Arc<AtomicBool>) -> Result<(), AppServerError> {
            *self.state.cancel.lock().unwrap() = Some(cancel.clone());
            match self.state.outcome.lock().unwrap().clone() {
                Outcome::SignsIn(user, email) => {
                    std::fs::write(self.home.join("auth.json"), sign_in(user, email)).unwrap();
                    Ok(())
                }
                Outcome::Fails(message) => Err(AppServerError::Refused(message.to_owned())),
                // The real sign-in ends this way once the dialog sets `cancel`; until then the dialog keeps waiting.
                Outcome::Waits => {
                    assert!(!cancel.load(Ordering::SeqCst));
                    Err(AppServerError::Cancelled)
                }
            }
        }
    }

    /// A Codex `auth.json` for this user and email, with an unsigned ID token.
    pub fn sign_in(user: &str, email: &str) -> String {
        let claims = serde_json::json!({"sub": user, "email": email}).to_string();
        let id_token = format!("e30.{}.sig", base64url(claims.as_bytes()));
        serde_json::json!({"tokens": {"access_token": "access", "account_id": "workspace-1", "id_token": id_token}})
            .to_string()
    }

    fn base64url(bytes: &[u8]) -> String {
        const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |acc, (ix, byte)| acc | u32::from(*byte) << (16 - 8 * ix));
            for ix in 0..=chunk.len() {
                out.push(DIGITS[(n >> (18 - 6 * ix) & 63) as usize] as char);
            }
        }
        out
    }
}

use codex_fixture::{FakeCodexSignIn, Outcome};

const MANAGED_CODEX: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "cx-1", "providerId": "Codex", "displayLabel": "Work", "enabled": true,
      "authenticationMethod": "OAuth" } ] }"#;

/// The Accounts page with `fake` standing in for the Codex CLI.
fn open_codex_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeCodexSignIn) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::codex_sign_in::init_with(cx, Arc::new(fake)));
    open_settings_page(cx, settings, MemoryCredentialStore::default(), 1)
}

fn codex_home(settings: &TempSettings, id: &str) -> PathBuf {
    settings.0.join("codex").join(id)
}

#[gpui_kit::test]
fn a_codex_account_signs_in_through_the_browser_and_shows_who_it_is(cx: &mut TestAppContext) {
    let settings = TempSettings::new("codex-sign-in", MANAGED_CODEX);
    let fake = FakeCodexSignIn::new(Outcome::SignsIn("user-1", "dev@example.com"));
    let handle = open_codex_accounts(cx, &settings, &fake);
    assert_eq!(
        label_of(cx, "account-detail-cx-1").as_deref(),
        Some("OAuth · Not signed in")
    );
    assert!(!exists(cx, handle, "sign-out-cx-1"));
    let requests = cx.update(|cx| SettingsHub::refresh_requests(cx));

    click(cx, handle, "sign-in-cx-1");
    let home = codex_home(&settings, "cx-1");
    assert_eq!(*fake.0.begun.lock().unwrap(), std::slice::from_ref(&home));
    // The home keeps its sign-in in a file the usage fetch reads.
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("cli_auth_credentials_store = \"file\""));
    // Signed in: the dialog closes, the account holds that identity, and the dashboard fetches again.
    assert!(!exists(cx, handle, "sign-in-status"));
    let identity = codexbar_providers::codex::signed_in_account(&home.join("auth.json")).unwrap();
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some(identity.as_str())
    );
    assert_eq!(
        label_of(cx, "account-detail-cx-1").as_deref(),
        Some("OAuth · dev@example.com")
    );
    let after_sign_in = cx.update(|cx| SettingsHub::refresh_requests(cx));
    assert!(after_sign_in > requests);
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("cx-1"), Some(&identity.as_str().to_owned()));

    // Signing out keeps the account and its identity, so its history waits for the next sign-in.
    click(cx, handle, "sign-out-cx-1");
    assert_eq!(*fake.0.signed_out.lock().unwrap(), std::slice::from_ref(&home));
    assert_eq!(
        label_of(cx, "account-detail-cx-1").as_deref(),
        Some("OAuth · Not signed in")
    );
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some(identity.as_str())
    );
    assert!(cx.update(|cx| SettingsHub::refresh_requests(cx)) > after_sign_in);
}

#[gpui_kit::test]
fn signing_an_account_in_to_another_identity_replaces_the_one_it_held(cx: &mut TestAppContext) {
    let settings = TempSettings::new("codex-switch", MANAGED_CODEX);
    let fake = FakeCodexSignIn::new(Outcome::SignsIn("user-1", "one@example.com"));
    let handle = open_codex_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-cx-1");
    let first = saved_settings(&settings).accounts()[0].external_id.clone().unwrap();
    *fake.0.outcome.lock().unwrap() = Outcome::SignsIn("user-2", "two@example.com");
    click(cx, handle, "sign-in-cx-1");
    let second = saved_settings(&settings).accounts()[0].external_id.clone().unwrap();
    assert_ne!(first, second);
    assert_eq!(
        label_of(cx, "account-detail-cx-1").as_deref(),
        Some("OAuth · two@example.com")
    );
}

#[gpui_kit::test]
fn a_failed_codex_sign_in_says_why_and_changes_nothing(cx: &mut TestAppContext) {
    let settings = TempSettings::new("codex-sign-in-fails", MANAGED_CODEX);
    let fake = FakeCodexSignIn::new(Outcome::Fails("Login was cancelled in the browser"));
    let handle = open_codex_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-cx-1");
    assert_eq!(
        label_of(cx, "sign-in-error").as_deref(),
        Some("Codex: Login was cancelled in the browser")
    );
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
    press(cx, handle, "escape");
    assert!(!exists(cx, handle, "sign-in-error"));
}

#[gpui_kit::test]
fn closing_the_sign_in_dialog_cancels_the_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new("codex-sign-in-cancel", MANAGED_CODEX);
    let fake = FakeCodexSignIn::new(Outcome::Waits);
    let handle = open_codex_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-cx-1");
    let status = label_of(cx, "sign-in-status").unwrap();
    assert!(
        status.starts_with("Finish signing in to ChatGPT in your browser"),
        "{status}"
    );
    assert!(exists(cx, handle, "sign-in-copy"));
    let cancel = fake.0.cancel.lock().unwrap().clone().unwrap();
    assert!(!cancel.load(std::sync::atomic::Ordering::SeqCst));
    press(cx, handle, "escape");
    assert!(!exists(cx, handle, "sign-in-status"));
    assert!(
        cancel.load(std::sync::atomic::Ordering::SeqCst),
        "closing the dialog cancels the sign-in"
    );
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
}

#[gpui_kit::test]
fn removing_a_codex_account_signs_it_out_and_deletes_its_folder(cx: &mut TestAppContext) {
    let settings = TempSettings::new("codex-remove", MANAGED_CODEX);
    let home = codex_home(&settings, "cx-1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        codex_fixture::sign_in("user-1", "dev@example.com"),
    )
    .unwrap();
    let fake = FakeCodexSignIn::default();
    let handle = open_codex_accounts(cx, &settings, &fake);
    assert!(exists(cx, handle, "sign-out-cx-1"));
    click(cx, handle, "remove-cx-1");
    press(cx, handle, "enter");
    assert!(saved_settings(&settings).accounts().is_empty());
    assert_eq!(*fake.0.signed_out.lock().unwrap(), std::slice::from_ref(&home));
    assert!(!home.exists());
}

#[gpui_kit::test]
fn each_codex_account_gets_its_own_adapter(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "codex-adapters",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-1", "providerId": "Codex", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "codex-aaaaaaaaaaaa" },
            { "id": "cx-2", "providerId": "Codex", "displayLabel": "Personal", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "cx-3", "providerId": "Codex", "displayLabel": "Off", "enabled": false,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let codex: Vec<(Option<String>, Option<String>)> = adapters
        .iter()
        .filter(|provider| provider.name() == "ChatGPT · Codex")
        .map(|provider| {
            (
                provider.account_id().map(str::to_owned),
                provider.account_label().map(str::to_owned),
            )
        })
        .collect();
    // The identity a signed-in account holds; the record itself before its first sign-in. Disabled accounts don't run.
    assert_eq!(
        codex,
        [
            (Some("codex-aaaaaaaaaaaa".to_owned()), Some("Work".to_owned())),
            (Some("cx-2".to_owned()), Some("Personal".to_owned())),
        ]
    );
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("cx-1").map(String::as_str), Some("codex-aaaaaaaaaaaa"));
    assert!(!owned.contains_key("cx-2"));
}

#[gpui_kit::test]
fn a_refresh_request_from_settings_fetches_again(cx: &mut TestAppContext) {
    let settings = TempSettings::new("refresh-request", "{}");
    let codex = FakeProvider::new(Provider::Codex, "codex-1", Some(0.3));
    let _dashboard = open_live(cx, &settings, vec![codex.clone()]);
    cx.run_until_parked();
    assert_eq!(codex.calls(), 1);
    cx.update(SettingsHub::request_refresh);
    cx.run_until_parked();
    assert_eq!(
        codex.calls(),
        2,
        "a sign-in is fetched at once, not at the next scheduled refresh"
    );
}

#[gpui_kit::test]
fn adding_a_codex_account_with_oauth_signs_it_in_right_away(cx: &mut TestAppContext) {
    let settings = TempSettings::new("codex-add", "{}");
    let fake = FakeCodexSignIn::new(Outcome::SignsIn("user-1", "dev@example.com"));
    let handle = open_codex_accounts(cx, &settings, &fake);
    click(cx, handle, "add-Codex");
    type_text(cx, handle, "Work");
    // Tab to the sign-in method and choose OAuth: from Automatic, four Downs (the first opens the list) reach it.
    press(cx, handle, "tab");
    for _ in 0..4 {
        press(cx, handle, "down");
    }
    press(cx, handle, "enter");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    let record = saved
        .accounts()
        .iter()
        .find(|record| record.method == codexbar_store::settings::AuthMethod::OAuth)
        .unwrap();
    assert_eq!(record.label, "Work");
    assert_eq!(*fake.0.begun.lock().unwrap(), [codex_home(&settings, &record.id)]);
    assert!(record.external_id.is_some(), "the finished sign-in is remembered");
    // The Codex CLI's own sign-in, shown until now as the implicit account, stays as an account of its own.
    let methods: Vec<_> = saved.accounts().iter().map(|record| record.method).collect();
    assert_eq!(
        methods,
        [
            codexbar_store::settings::AuthMethod::Automatic,
            codexbar_store::settings::AuthMethod::OAuth
        ]
    );
}

#[gpui_kit::test]
fn switching_a_codex_account_to_automatic_signs_out_its_own_home(cx: &mut TestAppContext) {
    let settings = TempSettings::new("codex-to-automatic", MANAGED_CODEX);
    let home = codex_home(&settings, "cx-1");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        codex_fixture::sign_in("user-1", "dev@example.com"),
    )
    .unwrap();
    let fake = FakeCodexSignIn::default();
    let handle = open_codex_accounts(cx, &settings, &fake);
    click(cx, handle, "edit-cx-1");
    // From OAuth back to Automatic.
    press(cx, handle, "tab");
    for _ in 0..4 {
        press(cx, handle, "up");
    }
    press(cx, handle, "enter");
    click(cx, handle, "account-save");
    assert_eq!(
        saved_settings(&settings).accounts()[0].method,
        codexbar_store::settings::AuthMethod::Automatic
    );
    assert_eq!(*fake.0.signed_out.lock().unwrap(), std::slice::from_ref(&home));
    assert!(!home.exists(), "no sign-in is left behind in the old home");
}

#[gpui_kit::test]
fn homes_signed_in_to_one_identity_show_it_once(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "codex-same-identity",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-1", "providerId": "Codex", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "codex-aaaaaaaaaaaa" },
            { "id": "cx-2", "providerId": "Codex", "displayLabel": "Again", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "codex-aaaaaaaaaaaa" } ] }"#,
    );
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let codex: Vec<Option<String>> = adapters
        .iter()
        .filter(|provider| provider.name() == "ChatGPT · Codex")
        .map(|provider| provider.account_id().map(str::to_owned))
        .collect();
    assert_eq!(codex, [Some("codex-aaaaaaaaaaaa".to_owned())]);
}

/// Answers every request with 503, so a test's fetch fails without touching the network.
struct Unavailable;

impl codexbar_providers::HttpClient for Unavailable {
    fn get(
        &self,
        _: &str,
        _: &[(&str, &str)],
    ) -> Result<codexbar_providers::HttpResponse, codexbar_providers::ProviderError> {
        Ok(codexbar_providers::HttpResponse::new(503, ""))
    }
}

#[gpui_kit::test]
fn saved_codex_usage_restores_per_account(cx: &mut TestAppContext) {
    use codexbar_providers::codex::CodexProvider;
    let settings = TempSettings::new(
        "codex-restore",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cx-3", "providerId": "Codex", "displayLabel": "Off", "enabled": false,
              "authenticationMethod": "OAuth", "externalAccountId": "codex-cccccccccccc" } ] }"#,
    );
    let signed_in = settings.0.join("codex").join("cx-2");
    std::fs::create_dir_all(&signed_in).unwrap();
    std::fs::write(
        signed_in.join("auth.json"),
        codex_fixture::sign_in("user-2", "two@example.com"),
    )
    .unwrap();
    let identity = codexbar_providers::codex::signed_in_account(&signed_in.join("auth.json")).unwrap();
    let now = chrono::Utc::now();
    let snapshot = |id: &str| AccountSnapshot::new(AccountId::new(id), Provider::Codex, Vec::new(), now);
    codexbar_store::snapshots::save_snapshots(
        &settings.0,
        &[
            snapshot("codex-aaaaaaaaaaaa"),
            snapshot(identity.as_str()),
            snapshot("codex-cccccccccccc"),
        ],
    )
    .unwrap();
    // A signed out (its home is empty) but still enabled, B signed in, C switched off.
    let signed_out = CodexProvider::new(Unavailable, settings.0.join("codex").join("cx-1").join("auth.json"))
        .managed()
        .with_account("codex-aaaaaaaaaaaa", "Work");
    let current = CodexProvider::new(Unavailable, signed_in.join("auth.json"))
        .managed()
        .with_account(identity.as_str(), "Personal");
    let dashboard = open_live_fixed(cx, &settings, vec![Arc::new(signed_out), Arc::new(current)]);
    let mut shown = ids(cx, &dashboard);
    shown.sort();
    let mut expected = vec!["codex-aaaaaaaaaaaa".to_owned(), identity.as_str().to_owned()];
    expected.sort();
    assert_eq!(
        shown, expected,
        "a signed-out account keeps its usage; a switched-off one stays hidden"
    );
}

// Copilot accounts CodexBar signs in (#79): the GitHub CLI's device sign-in, its token kept in Credential Manager,
// sign-out, duplicates, cancellation and org billing settings, with a fake standing in for the GitHub CLI.

mod github_fixture {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use codexbar_providers::gh_login::{DeviceCode, GhAccount, GhLoginError};

    use crate::github_sign_in::{PendingSignIn, SignInService};

    #[derive(Clone, Default)]
    pub enum Outcome {
        SignsIn(&'static str),
        /// GitHub approves, and the user closes the dialog in the same moment.
        SignsInAsCancelled(&'static str),
        Fails,
        #[default]
        Waits,
    }

    #[derive(Default)]
    pub struct State {
        pub outcome: Mutex<Outcome>,
        pub parents: Mutex<Vec<PathBuf>>,
        pub scopes: Mutex<Vec<String>>,
        pub cancel: Mutex<Option<Arc<AtomicBool>>>,
        /// A billing check that fails with this message (#104).
        pub billing_refusal: Mutex<Option<String>>,
        /// Each billing check: the token and the organization it was for.
        pub billing_checks: Mutex<Vec<(String, Option<String>)>>,
    }

    #[derive(Default, Clone)]
    pub struct FakeGitHub(pub Arc<State>);

    impl FakeGitHub {
        pub fn new(outcome: Outcome) -> Self {
            let fake = Self::default();
            *fake.0.outcome.lock().unwrap() = outcome;
            fake
        }
    }

    impl SignInService for FakeGitHub {
        fn begin(
            &self,
            parent: &Path,
            scopes: &[&str],
            _: &AtomicBool,
        ) -> Result<Box<dyn PendingSignIn>, GhLoginError> {
            self.0.parents.lock().unwrap().push(parent.to_owned());
            *self.0.scopes.lock().unwrap() = scopes.iter().map(|scope| (*scope).to_owned()).collect();
            Ok(Box::new(Pending(self.0.clone())))
        }

        fn verify_billing(&self, token: &str, organization: Option<&str>) -> Result<String, String> {
            self.0
                .billing_checks
                .lock()
                .unwrap()
                .push((token.to_owned(), organization.map(str::to_owned)));
            match self.0.billing_refusal.lock().unwrap().clone() {
                Some(message) => Err(message),
                // The token names its user: `gho_token_for_<user>`.
                None => Ok(token.trim_start_matches("gho_token_for_").to_owned()),
            }
        }
    }

    struct Pending(Arc<State>);

    impl PendingSignIn for Pending {
        fn device(&self) -> DeviceCode {
            DeviceCode {
                code: "ABCD-1234".to_owned(),
                url: "https://github.com/login/device".to_owned(),
            }
        }

        fn finish(self: Box<Self>, _: Duration, cancel: Arc<AtomicBool>) -> Result<GhAccount, GhLoginError> {
            *self.0.cancel.lock().unwrap() = Some(cancel.clone());
            match self.0.outcome.lock().unwrap().clone() {
                Outcome::SignsIn(user) => Ok(GhAccount {
                    username: user.to_owned(),
                    token: format!("gho_token_for_{user}"),
                }),
                Outcome::SignsInAsCancelled(user) => {
                    cancel.store(true, Ordering::SeqCst);
                    Ok(GhAccount {
                        username: user.to_owned(),
                        token: format!("gho_token_for_{user}"),
                    })
                }
                Outcome::Fails => Err(GhLoginError::Failed),
                Outcome::Waits => {
                    assert!(!cancel.load(Ordering::SeqCst));
                    Err(GhLoginError::Cancelled)
                }
            }
        }
    }
}

use github_fixture::FakeGitHub;

const MANAGED_COPILOT: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "gh-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
      "authenticationMethod": "OAuth" } ] }"#;

fn open_copilot_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeGitHub) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::github_sign_in::init_with(cx, Arc::new(fake)));
    open_settings_page(cx, settings, MemoryCredentialStore::default(), 1)
}

#[gpui_kit::test]
fn a_copilot_account_signs_in_with_a_github_code_and_keeps_its_own_token(cx: &mut TestAppContext) {
    let settings = TempSettings::new("github-sign-in", MANAGED_COPILOT);
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_copilot_accounts(cx, &settings, &fake);
    assert_eq!(
        label_of(cx, "account-detail-gh-1").as_deref(),
        Some("OAuth · Not signed in")
    );
    click(cx, handle, "sign-in-gh-1");
    // The private GitHub CLI folder goes in CodexBar's settings folder, never the user's own gh config.
    assert_eq!(*fake.0.parents.lock().unwrap(), std::slice::from_ref(&settings.0));
    assert!(
        !exists(cx, handle, "github-sign-in-status"),
        "the dialog closes once signed in"
    );
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some("octocat")
    );
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "gh-1"));
    assert!(
        stored.ok().flatten().as_deref() == Some("gho_token_for_octocat"),
        "the token is kept for the account"
    );
    assert_eq!(label_of(cx, "account-detail-gh-1").as_deref(), Some("OAuth · octocat"));

    // The account is fetched with that token, and the GitHub CLI isn't asked for anyone else.
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    assert_eq!(adapters.iter().filter(|a| a.name() == "Copilot").count(), 1);
    assert!(!cx.update(|cx| crate::providers::copilot_discovers_all(SettingsHub::global(cx))));
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("gh-1").map(String::as_str), Some("copilot-octocat"));

    // Signing out deletes CodexBar's token and keeps the account.
    click(cx, handle, "sign-out-gh-1");
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "gh-1"));
    assert_eq!(stored.ok().flatten(), None);
    assert_eq!(
        label_of(cx, "account-detail-gh-1").as_deref(),
        Some("OAuth · octocat · Not signed in")
    );
    assert_eq!(saved_settings(&settings).accounts().len(), 1);
}

#[gpui_kit::test]
fn the_github_sign_in_dialog_shows_the_code_and_cancels_when_closed(cx: &mut TestAppContext) {
    let settings = TempSettings::new("github-sign-in-cancel", MANAGED_COPILOT);
    let fake = FakeGitHub::new(github_fixture::Outcome::Waits);
    let handle = open_copilot_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gh-1");
    assert_eq!(
        label_of(cx, "github-sign-in-code").as_deref(),
        Some("One-time code ABCD-1234")
    );
    assert!(exists(cx, handle, "github-sign-in-copy") && exists(cx, handle, "github-sign-in-open"));
    let cancel = fake.0.cancel.lock().unwrap().clone().unwrap();
    press(cx, handle, "escape");
    assert!(!exists(cx, handle, "github-sign-in-code"));
    assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
}

#[gpui_kit::test]
fn a_failed_github_sign_in_says_so(cx: &mut TestAppContext) {
    let settings = TempSettings::new("github-sign-in-fails", MANAGED_COPILOT);
    let fake = FakeGitHub::new(github_fixture::Outcome::Fails);
    let handle = open_copilot_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gh-1");
    assert_eq!(
        label_of(cx, "github-sign-in-error").as_deref(),
        Some("The GitHub CLI didn't complete the sign-in.")
    );
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
}

#[gpui_kit::test]
fn a_github_user_already_added_is_not_added_twice(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-duplicate",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gh-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "cli-1", "providerId": "Copilot", "displayLabel": "CLI", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "OctoCat" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_copilot_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gh-1");
    assert_eq!(
        label_of(cx, "github-sign-in-error").as_deref(),
        Some("octocat is already added as “CLI”.")
    );
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "gh-1"));
    assert_eq!(stored.ok().flatten(), None, "no token is kept for the refused sign-in");
}

#[gpui_kit::test]
fn org_billing_settings_are_saved_per_copilot_account(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-billing",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cli-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "dev" } ] }"#,
    );
    let handle = open_copilot_accounts(cx, &settings, &FakeGitHub::default());
    click(cx, handle, "edit-cli-1");
    // Name, method, username, then the three billing fields.
    for _ in 0..3 {
        press(cx, handle, "tab");
    }
    type_text(cx, handle, "acme");
    press(cx, handle, "tab");
    type_text(cx, handle, "acme-eng");
    press(cx, handle, "tab");
    type_text(cx, handle, "lots");
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("The pool total is a whole number of AI credits.")
    );
    cx.update_window(handle, |_, window, cx| window.input("\u{8}\u{8}\u{8}\u{8}", cx))
        .unwrap();
    press(cx, handle, "secondary-a");
    type_text(cx, handle, "12,000");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    let record = &saved.accounts()[0];
    assert_eq!(record.copilot_enterprise.as_deref(), Some("acme"));
    assert_eq!(record.copilot_organization.as_deref(), Some("acme-eng"));
    assert_eq!(record.copilot_pool_total, Some(12_000));
    assert_eq!(record.external_id.as_deref(), Some("dev"));
}

#[gpui_kit::test]
fn a_copilot_account_with_org_billing_asks_github_for_billing_access(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-billing-scope",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gh-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "OAuth", "copilotEnterprise": "acme", "copilotOrganization": "acme-eng" },
            { "id": "gh-2", "providerId": "Copilot", "displayLabel": "Home", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_copilot_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gh-1");
    assert_eq!(*fake.0.scopes.lock().unwrap(), ["manage_billing:enterprise"]);
    *fake.0.outcome.lock().unwrap() = github_fixture::Outcome::SignsIn("homeuser");
    click(cx, handle, "sign-in-gh-2");
    assert!(
        fake.0.scopes.lock().unwrap().is_empty(),
        "no extra scope without org billing"
    );
}

#[gpui_kit::test]
fn a_sign_in_that_cant_be_saved_keeps_the_previous_token(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-rollback",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gh-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "olduser" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("newuser"));
    let handle = open_copilot_accounts(cx, &settings, &fake);
    cx.update(|cx| {
        codexbar_store::credentials::write_long(SettingsHub::global(cx).credentials().as_ref(), "gh-1", "gho_old")
    })
    .unwrap();
    // The settings file can't be written while the sign-in runs.
    let unsavable = Unsavable::new(&settings);
    click(cx, handle, "sign-in-gh-1");
    drop(unsavable);
    let error = label_of(cx, "github-sign-in-error").unwrap_or_default();
    assert!(error.starts_with("The sign-in couldn't be saved"), "{error}");
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "gh-1"));
    assert!(
        stored.ok().flatten().as_deref() == Some("gho_old"),
        "the account keeps its previous user's token"
    );
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some("olduser")
    );
}

#[gpui_kit::test]
fn an_unreadable_copilot_token_is_shown_as_such(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-unreadable",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gh-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "octocat" } ] }"#,
    );
    cx.update(|cx| crate::github_sign_in::init_with(cx, Arc::new(FakeGitHub::default())));
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::failing(), 1);
    assert_eq!(
        label_of(cx, "account-detail-gh-1").as_deref(),
        Some(concat!(
            "OAuth · Its token couldn't be read from ",
            codexbar_core::secret_store_name!()
        ))
    );
}

#[gpui_kit::test]
fn a_sign_in_cancelled_as_github_approves_keeps_nothing(cx: &mut TestAppContext) {
    let settings = TempSettings::new("github-cancel-late", MANAGED_COPILOT);
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsInAsCancelled("octocat"));
    let handle = open_copilot_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gh-1");
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "gh-1"));
    assert_eq!(stored.ok().flatten(), None, "a cancelled sign-in keeps no token");
}

#[gpui_kit::test]
fn org_billing_on_a_github_cli_account_needs_its_username(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-billing-username",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cli-1", "providerId": "Copilot", "displayLabel": "Every gh account", "enabled": true,
              "authenticationMethod": "CommandLine" } ] }"#,
    );
    let handle = open_copilot_accounts(cx, &settings, &FakeGitHub::default());
    click(cx, handle, "edit-cli-1");
    // Name, method, username (left blank), then Enterprise.
    for _ in 0..3 {
        press(cx, handle, "tab");
    }
    type_text(cx, handle, "acme");
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("Org billing needs this account's GitHub username.")
    );
    assert_eq!(saved_settings(&settings).accounts()[0].copilot_enterprise, None);
}

#[gpui_kit::test]
fn an_organization_card_is_owned_while_an_account_bills_it(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-org-owned",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cli-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "dev",
              "copilotEnterprise": "acme", "copilotOrganization": "Acme-Eng" },
            { "id": "cli-2", "providerId": "Copilot", "displayLabel": "Off", "enabled": false,
              "authenticationMethod": "CommandLine", "externalAccountId": "other",
              "copilotEnterprise": "acme", "copilotOrganization": "other-org" },
            { "id": "cli-3", "providerId": "Copilot", "displayLabel": "Business", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "owner",
              "copilotOrganization": "hemsoft-dev" } ] }"#,
    );
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("cli-1").map(String::as_str), Some("copilot-dev"));
    assert_eq!(owned.get("cli-1#org").map(String::as_str), Some("copilotorg-acme-eng"));
    assert!(!owned.contains_key("cli-2#org"), "a switched-off account bills nothing");
    // #233: an organization billed on its own, with no enterprise, has its card too.
    assert_eq!(
        owned.get("cli-3#org").map(String::as_str),
        Some("copilotorg-hemsoft-dev")
    );
}

#[gpui_kit::test]
fn org_billing_without_an_enterprise_is_saved_and_asks_for_no_enterprise_access(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "github-billing-business",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cli-1", "providerId": "Copilot", "displayLabel": "Business", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "owner" },
            { "id": "gh-1", "providerId": "Copilot", "displayLabel": "Signed in", "enabled": true,
              "authenticationMethod": "OAuth", "copilotOrganization": "hemsoft-dev" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_copilot_accounts(cx, &settings, &fake);
    click(cx, handle, "edit-cli-1");
    // Name, method, username, Enterprise (left blank), then Organization.
    for _ in 0..4 {
        press(cx, handle, "tab");
    }
    type_text(cx, handle, "hemsoft-dev");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    let record = &saved.accounts()[0];
    assert_eq!(record.copilot_enterprise, None);
    assert_eq!(record.copilot_organization.as_deref(), Some("hemsoft-dev"));
    // An organization's own billing is read with the GitHub CLI's scopes; only an enterprise needs more.
    click(cx, handle, "sign-in-gh-1");
    assert!(fake.0.scopes.lock().unwrap().is_empty(), "no enterprise billing scope");
}

// Claude accounts CodexBar signs in (#80): a Claude Code window for the account's own folder, its identity, sign-out,
// cancellation and removal, with a fake standing in for Claude Code.

mod claude_fixture {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use codexbar_providers::claude_cli::ClaudeCliError;

    use crate::claude_sign_in::{PendingSignIn, SignInService};

    #[derive(Clone, Default)]
    pub enum Outcome {
        SignsIn(&'static str),
        Fails,
        #[default]
        Waits,
    }

    #[derive(Default)]
    pub struct State {
        pub outcome: Mutex<Outcome>,
        pub opened: Mutex<Vec<PathBuf>>,
        pub signed_out: Mutex<Vec<PathBuf>>,
        pub cancel: Mutex<Option<Arc<AtomicBool>>>,
    }

    #[derive(Default, Clone)]
    pub struct FakeClaude(pub Arc<State>);

    impl FakeClaude {
        pub fn new(outcome: Outcome) -> Self {
            let fake = Self::default();
            *fake.0.outcome.lock().unwrap() = outcome;
            fake
        }
    }

    impl SignInService for FakeClaude {
        fn begin(&self, config: &Path, _: &AtomicBool) -> Result<Box<dyn PendingSignIn>, ClaudeCliError> {
            self.0.opened.lock().unwrap().push(config.to_owned());
            Ok(Box::new(Pending {
                state: self.0.clone(),
                config: config.to_owned(),
            }))
        }

        fn sign_out(&self, config: &Path) -> Result<(), ClaudeCliError> {
            self.0.signed_out.lock().unwrap().push(config.to_owned());
            let _ = std::fs::remove_file(config.join(".credentials.json"));
            Ok(())
        }
    }

    struct Pending {
        state: Arc<State>,
        config: PathBuf,
    }

    impl PendingSignIn for Pending {
        fn finish(self: Box<Self>, _: Duration, cancel: Arc<AtomicBool>) -> Result<(), ClaudeCliError> {
            *self.state.cancel.lock().unwrap() = Some(cancel.clone());
            match self.state.outcome.lock().unwrap().clone() {
                Outcome::SignsIn(user) => {
                    sign_in(&self.config, user);
                    Ok(())
                }
                Outcome::Fails => Err(ClaudeCliError::Failed),
                Outcome::Waits => {
                    assert!(!cancel.load(Ordering::SeqCst));
                    Err(ClaudeCliError::Cancelled)
                }
            }
        }
    }

    /// What Claude Code leaves in a folder after signing `user` in.
    pub fn sign_in(config: &Path, user: &str) {
        std::fs::create_dir_all(config).unwrap();
        std::fs::write(
            config.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-test","refreshToken":"r","expiresAt":4102444800000,"subscriptionType":"max"}}"#,
        )
        .unwrap();
        std::fs::write(
            config.join(".claude.json"),
            format!(
                r#"{{"oauthAccount":{{"accountUuid":"{user}","organizationUuid":"org-1","emailAddress":"{user}@example.com"}}}}"#
            ),
        )
        .unwrap();
    }
}

use claude_fixture::FakeClaude;

const MANAGED_CLAUDE: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "cl-1", "providerId": "Claude", "displayLabel": "Work", "enabled": true,
      "authenticationMethod": "BrowserSession" } ] }"#;

fn open_claude_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeClaude) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::claude_sign_in::init_with(cx, Arc::new(fake)));
    open_settings_page(cx, settings, MemoryCredentialStore::default(), 1)
}

fn claude_folder(settings: &TempSettings, id: &str) -> PathBuf {
    settings.0.join("claude").join(id)
}

#[gpui_kit::test]
fn a_claude_account_signs_in_through_claude_code_and_shows_who_it_is(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-sign-in", MANAGED_CLAUDE);
    let fake = FakeClaude::new(claude_fixture::Outcome::SignsIn("dev"));
    let handle = open_claude_accounts(cx, &settings, &fake);
    assert_eq!(
        label_of(cx, "account-detail-cl-1").as_deref(),
        Some("Browser session · Not signed in")
    );
    let requests = cx.update(|cx| SettingsHub::refresh_requests(cx));
    click(cx, handle, "sign-in-cl-1");
    let folder = claude_folder(&settings, "cl-1");
    assert_eq!(*fake.0.opened.lock().unwrap(), std::slice::from_ref(&folder));
    assert!(
        !exists(cx, handle, "claude-sign-in-status"),
        "the dialog closes once signed in"
    );
    let identity = codexbar_providers::claude::signed_in_identity(&folder.join(".claude.json"))
        .unwrap()
        .0;
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some(identity.as_str())
    );
    assert_eq!(
        label_of(cx, "account-detail-cl-1").as_deref(),
        Some("Browser session · dev@example.com")
    );
    assert!(cx.update(|cx| SettingsHub::refresh_requests(cx)) > requests);
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("cl-1"), Some(&identity.as_str().to_owned()));

    click(cx, handle, "sign-out-cl-1");
    assert_eq!(*fake.0.signed_out.lock().unwrap(), std::slice::from_ref(&folder));
    assert_eq!(
        label_of(cx, "account-detail-cl-1").as_deref(),
        Some("Browser session · Not signed in")
    );
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some(identity.as_str())
    );
}

#[gpui_kit::test]
fn closing_the_claude_dialog_closes_its_window(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-cancel", MANAGED_CLAUDE);
    let fake = FakeClaude::new(claude_fixture::Outcome::Waits);
    let handle = open_claude_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-cl-1");
    let status = label_of(cx, "claude-sign-in-status").unwrap();
    assert!(status.starts_with("A Claude Code window opened"), "{status}");
    let cancel = fake.0.cancel.lock().unwrap().clone().unwrap();
    press(cx, handle, "escape");
    assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
}

#[gpui_kit::test]
fn a_failed_claude_sign_in_says_so(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-fails", MANAGED_CLAUDE);
    let handle = open_claude_accounts(cx, &settings, &FakeClaude::new(claude_fixture::Outcome::Fails));
    click(cx, handle, "sign-in-cl-1");
    assert_eq!(
        label_of(cx, "claude-sign-in-error").as_deref(),
        Some("Claude Code didn't complete the sign-in.")
    );
}

#[gpui_kit::test]
fn removing_a_claude_account_signs_it_out_and_deletes_its_folder(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-remove", MANAGED_CLAUDE);
    let folder = claude_folder(&settings, "cl-1");
    claude_fixture::sign_in(&folder, "dev");
    let fake = FakeClaude::default();
    let handle = open_claude_accounts(cx, &settings, &fake);
    click(cx, handle, "remove-cl-1");
    press(cx, handle, "enter");
    assert!(saved_settings(&settings).accounts().is_empty());
    assert_eq!(*fake.0.signed_out.lock().unwrap(), std::slice::from_ref(&folder));
    assert!(!folder.exists());
}

#[gpui_kit::test]
fn adding_a_claude_account_with_a_browser_session_signs_it_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-add", "{}");
    let fake = FakeClaude::new(claude_fixture::Outcome::SignsIn("dev"));
    let handle = open_claude_accounts(cx, &settings, &fake);
    click(cx, handle, "add-Claude");
    type_text(cx, handle, "Work");
    // From OAuth (Claude's default) one step down to Browser session; the first Down opens the list.
    press(cx, handle, "tab");
    for _ in 0..2 {
        press(cx, handle, "down");
    }
    press(cx, handle, "enter");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    let record = saved
        .accounts()
        .iter()
        .find(|record| record.method == codexbar_store::settings::AuthMethod::BrowserSession)
        .unwrap();
    // Claude Code's own sign-in, shown until now as the implicit account, stays as an account of its own.
    let methods: Vec<_> = saved.accounts().iter().map(|record| record.method).collect();
    assert_eq!(
        methods,
        [
            codexbar_store::settings::AuthMethod::OAuth,
            codexbar_store::settings::AuthMethod::BrowserSession
        ]
    );
    assert_eq!(*fake.0.opened.lock().unwrap(), [claude_folder(&settings, &record.id)]);
    assert!(record.external_id.is_some());
}

#[gpui_kit::test]
fn each_claude_account_gets_its_own_adapter_and_shares_none(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "claude-adapters",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cl-1", "providerId": "Claude", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "BrowserSession", "externalAccountId": "claude-aaaaaaaaaaaa" },
            { "id": "cl-2", "providerId": "Claude", "displayLabel": "Again", "enabled": true,
              "authenticationMethod": "BrowserSession", "externalAccountId": "claude-aaaaaaaaaaaa" },
            { "id": "cl-3", "providerId": "Claude", "displayLabel": "Home", "enabled": true,
              "authenticationMethod": "BrowserSession" } ] }"#,
    );
    // Both folders are signed in to the same Claude account.
    claude_fixture::sign_in(&claude_folder(&settings, "cl-1"), "same");
    claude_fixture::sign_in(&claude_folder(&settings, "cl-2"), "same");
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let claude: Vec<Option<String>> = adapters
        .iter()
        .filter(|provider| provider.name() == "Claude")
        .map(|provider| provider.account_id().map(str::to_owned))
        .collect();
    // One identity shows once; an account not signed in yet reports under its record.
    assert_eq!(
        claude,
        [Some("claude-aaaaaaaaaaaa".to_owned()), Some("cl-3".to_owned())]
    );
}

#[gpui_kit::test]
fn a_signed_out_claude_account_doesnt_hide_a_signed_in_one(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "claude-signed-out-claim",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cl-1", "providerId": "Claude", "displayLabel": "Old", "enabled": true,
              "authenticationMethod": "BrowserSession", "externalAccountId": "claude-aaaaaaaaaaaa" },
            { "id": "cl-2", "providerId": "Claude", "displayLabel": "Current", "enabled": true,
              "authenticationMethod": "BrowserSession", "externalAccountId": "claude-aaaaaaaaaaaa" } ] }"#,
    );
    // Only the second folder is signed in.
    claude_fixture::sign_in(&claude_folder(&settings, "cl-2"), "same");
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let labels: Vec<Option<String>> = adapters
        .iter()
        .filter(|provider| provider.name() == "Claude")
        .map(|provider| provider.account_label().map(str::to_owned))
        .collect();
    // Only the signed-in folder shows the account; the signed-out one would only add a failure for it.
    assert_eq!(labels, [Some("Current".to_owned())]);
}

#[gpui_kit::test]
fn claude_codes_own_folder_keeps_the_account_neutral_id(cx: &mut TestAppContext) {
    // Other Claude apps can rename the account in its .claude.json without changing the CLI's credentials, so it is
    // never named by that file.
    let settings = TempSettings::new(
        "claude-default-id",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cl-own", "providerId": "Claude", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "cl-1", "providerId": "Claude", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "BrowserSession" } ] }"#,
    );
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let own = adapters
        .iter()
        .find(|provider| provider.name() == "Claude" && provider.account_label() == Some("Mine"))
        .expect("Claude Code's own folder has an adapter");
    // Configured among several, it reports under its record, never an identity read from the shared profile.
    assert_eq!(own.account_id(), Some("cl-own"));
}

// Cursor accounts CodexBar signs in (#81): the Cursor CLI's sign-in in the account's own folder, the confirmation
// before replacing a sign-in, cancellation, failure and removal, with a fake standing in for the Cursor CLI.

mod cursor_fixture {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use codexbar_providers::cursor_cli::CursorCliError;

    use crate::cursor_sign_in::{PendingSignIn, SignInService};

    #[derive(Clone, Default)]
    pub enum Outcome {
        SignsIn(&'static str),
        Fails,
        #[default]
        Waits,
    }

    #[derive(Default)]
    pub struct State {
        pub outcome: Mutex<Outcome>,
        pub begun: Mutex<Vec<PathBuf>>,
        pub signed_out: Mutex<Vec<PathBuf>>,
        pub cancel: Mutex<Option<Arc<AtomicBool>>>,
        pub user: Mutex<Option<String>>,
    }

    #[derive(Default, Clone)]
    pub struct FakeCursor(pub Arc<State>);

    impl FakeCursor {
        pub fn new(outcome: Outcome) -> Self {
            let fake = Self::default();
            *fake.0.outcome.lock().unwrap() = outcome;
            fake
        }
    }

    impl SignInService for FakeCursor {
        fn begin(&self, home: &Path, _: &AtomicBool) -> Result<Box<dyn PendingSignIn>, CursorCliError> {
            self.0.begun.lock().unwrap().push(home.to_owned());
            Ok(Box::new(Pending {
                state: self.0.clone(),
                home: home.to_owned(),
            }))
        }

        fn sign_out(&self, home: &Path) -> Result<(), CursorCliError> {
            self.0.signed_out.lock().unwrap().push(home.to_owned());
            let _ = std::fs::remove_file(codexbar_providers::cursor_cli::auth_path(home));
            Ok(())
        }

        fn email(&self, _: &Path) -> Option<String> {
            self.0
                .user
                .lock()
                .unwrap()
                .clone()
                .map(|user| format!("{user}@example.com"))
        }
    }

    struct Pending {
        state: Arc<State>,
        home: PathBuf,
    }

    impl PendingSignIn for Pending {
        fn url(&self) -> String {
            "https://cursor.com/loginDeepControl?challenge=x".to_owned()
        }

        fn finish(self: Box<Self>, _: Duration, cancel: Arc<AtomicBool>) -> Result<(), CursorCliError> {
            *self.state.cancel.lock().unwrap() = Some(cancel.clone());
            match self.state.outcome.lock().unwrap().clone() {
                Outcome::SignsIn(user) => {
                    sign_in(&self.home, user);
                    *self.state.user.lock().unwrap() = Some(user.to_owned());
                    Ok(())
                }
                Outcome::Fails => Err(CursorCliError::Failed),
                Outcome::Waits => {
                    assert!(!cancel.load(Ordering::SeqCst));
                    Err(CursorCliError::Cancelled)
                }
            }
        }
    }

    /// What the Cursor CLI leaves in a folder after signing `user` in: a token whose subject is that user.
    pub fn sign_in(home: &Path, user: &str) {
        let path = codexbar_providers::cursor_cli::auth_path(home);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let claims = serde_json::json!({"sub": format!("auth0|{user}"), "type": "session"}).to_string();
        let token = format!("e30.{}.sig", base64url(claims.as_bytes()));
        std::fs::write(
            path,
            serde_json::json!({"accessToken": token, "refreshToken": "r"}).to_string(),
        )
        .unwrap();
    }

    fn base64url(bytes: &[u8]) -> String {
        const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |acc, (ix, byte)| acc | u32::from(*byte) << (16 - 8 * ix));
            for ix in 0..=chunk.len() {
                out.push(DIGITS[(n >> (18 - 6 * ix) & 63) as usize] as char);
            }
        }
        out
    }
}

use cursor_fixture::FakeCursor;

const MANAGED_CURSOR: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "cu-1", "providerId": "Cursor", "displayLabel": "Work", "enabled": true,
      "authenticationMethod": "OAuth" } ] }"#;

fn open_cursor_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeCursor) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::cursor_sign_in::init_with(cx, Arc::new(fake)));
    open_settings_page(cx, settings, MemoryCredentialStore::default(), 1)
}

fn cursor_home(settings: &TempSettings, id: &str) -> PathBuf {
    settings.0.join("cursor").join(id)
}

#[gpui_kit::test]
fn a_cursor_account_signs_in_through_the_cursor_cli_and_shows_who_it_is(cx: &mut TestAppContext) {
    let settings = TempSettings::new("cursor-sign-in", MANAGED_CURSOR);
    let fake = FakeCursor::new(cursor_fixture::Outcome::SignsIn("dev"));
    let handle = open_cursor_accounts(cx, &settings, &fake);
    assert_eq!(
        label_of(cx, "account-detail-cu-1").as_deref(),
        Some("OAuth · Not signed in")
    );
    click(cx, handle, "sign-in-cu-1");
    let home = cursor_home(&settings, "cu-1");
    assert_eq!(*fake.0.begun.lock().unwrap(), std::slice::from_ref(&home));
    assert!(
        !exists(cx, handle, "cursor-sign-in-status"),
        "the dialog closes once signed in"
    );
    let identity =
        codexbar_providers::cursor::signed_in_account(&codexbar_providers::cursor_cli::auth_path(&home)).unwrap();
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some(identity.as_str())
    );
    assert_eq!(
        label_of(cx, "account-detail-cu-1").as_deref(),
        Some("OAuth · dev@example.com")
    );
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("cu-1"), Some(&identity.as_str().to_owned()));

    click(cx, handle, "sign-out-cu-1");
    assert_eq!(*fake.0.signed_out.lock().unwrap(), std::slice::from_ref(&home));
    assert_eq!(
        label_of(cx, "account-detail-cu-1").as_deref(),
        Some("OAuth · Not signed in")
    );
}

#[gpui_kit::test]
fn replacing_a_cursor_sign_in_asks_first_and_updates_who_it_is(cx: &mut TestAppContext) {
    let settings = TempSettings::new("cursor-replace", MANAGED_CURSOR);
    let fake = FakeCursor::new(cursor_fixture::Outcome::SignsIn("first"));
    let handle = open_cursor_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-cu-1");
    let first = saved_settings(&settings).accounts()[0].external_id.clone().unwrap();
    assert_eq!(
        label_of(cx, "account-detail-cu-1").as_deref(),
        Some("OAuth · first@example.com")
    );

    // Signing in again asks first; Escape keeps the sign-in as it is.
    *fake.0.outcome.lock().unwrap() = cursor_fixture::Outcome::SignsIn("second");
    click(cx, handle, "sign-in-cu-1");
    assert_eq!(
        fake.0.begun.lock().unwrap().len(),
        1,
        "nothing starts before the confirmation"
    );
    press(cx, handle, "escape");
    assert_eq!(fake.0.begun.lock().unwrap().len(), 1);
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some(first.as_str())
    );

    // Confirmed, the new account replaces it, and the row says who it is now.
    click(cx, handle, "sign-in-cu-1");
    press(cx, handle, "enter");
    assert_eq!(fake.0.begun.lock().unwrap().len(), 2);
    let second = saved_settings(&settings).accounts()[0].external_id.clone().unwrap();
    assert_ne!(first, second);
    assert_eq!(
        label_of(cx, "account-detail-cu-1").as_deref(),
        Some("OAuth · second@example.com")
    );
}

#[gpui_kit::test]
fn closing_the_cursor_dialog_cancels_and_a_failure_says_so(cx: &mut TestAppContext) {
    let settings = TempSettings::new("cursor-cancel", MANAGED_CURSOR);
    let fake = FakeCursor::new(cursor_fixture::Outcome::Waits);
    let handle = open_cursor_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-cu-1");
    assert!(exists(cx, handle, "cursor-sign-in-open") && exists(cx, handle, "cursor-sign-in-copy"));
    let cancel = fake.0.cancel.lock().unwrap().clone().unwrap();
    press(cx, handle, "escape");
    assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);

    *fake.0.outcome.lock().unwrap() = cursor_fixture::Outcome::Fails;
    click(cx, handle, "sign-in-cu-1");
    assert_eq!(
        label_of(cx, "cursor-sign-in-error").as_deref(),
        Some("The Cursor CLI didn't complete the sign-in.")
    );
}

#[gpui_kit::test]
fn removing_a_cursor_account_signs_it_out_and_deletes_its_folder(cx: &mut TestAppContext) {
    let settings = TempSettings::new("cursor-remove", MANAGED_CURSOR);
    let home = cursor_home(&settings, "cu-1");
    cursor_fixture::sign_in(&home, "dev");
    let fake = FakeCursor::default();
    let handle = open_cursor_accounts(cx, &settings, &fake);
    click(cx, handle, "remove-cu-1");
    press(cx, handle, "enter");
    assert!(saved_settings(&settings).accounts().is_empty());
    assert_eq!(*fake.0.signed_out.lock().unwrap(), std::slice::from_ref(&home));
    assert!(!home.exists());
}

#[gpui_kit::test]
fn adding_a_cursor_account_with_oauth_keeps_the_cursor_apps_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new("cursor-add", "{}");
    let fake = FakeCursor::new(cursor_fixture::Outcome::SignsIn("dev"));
    let handle = open_cursor_accounts(cx, &settings, &fake);
    click(cx, handle, "add-Cursor");
    type_text(cx, handle, "Work");
    // From Automatic, four Downs (the first opens the list) reach OAuth.
    press(cx, handle, "tab");
    for _ in 0..4 {
        press(cx, handle, "down");
    }
    press(cx, handle, "enter");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    let methods: Vec<_> = saved.accounts().iter().map(|record| record.method).collect();
    assert_eq!(
        methods,
        [
            codexbar_store::settings::AuthMethod::Automatic,
            codexbar_store::settings::AuthMethod::OAuth
        ]
    );
    let record = &saved.accounts()[1];
    assert_eq!(*fake.0.begun.lock().unwrap(), [cursor_home(&settings, &record.id)]);
}

#[gpui_kit::test]
fn each_cursor_account_gets_its_own_adapter(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "cursor-adapters",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cu-1", "providerId": "Cursor", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "cu-2", "providerId": "Cursor", "displayLabel": "Again", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "cu-3", "providerId": "Cursor", "displayLabel": "Home", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    // Work and Again are signed in to the same Cursor account; Home isn't signed in.
    cursor_fixture::sign_in(&cursor_home(&settings, "cu-1"), "same");
    cursor_fixture::sign_in(&cursor_home(&settings, "cu-2"), "same");
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let labels: Vec<Option<String>> = adapters
        .iter()
        .filter(|provider| provider.name() == "Cursor")
        .map(|provider| provider.account_label().map(str::to_owned))
        .collect();
    assert_eq!(labels, [Some("Work".to_owned()), Some("Home".to_owned())]);
}

#[gpui_kit::test]
fn a_signed_out_cursor_account_doesnt_hide_a_signed_in_one(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "cursor-signed-out-first",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cu-1", "providerId": "Cursor", "displayLabel": "Old", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "cursor-aaaaaaaaaaaa" },
            { "id": "cu-2", "providerId": "Cursor", "displayLabel": "Current", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "cursor-aaaaaaaaaaaa" } ] }"#,
    );
    cursor_fixture::sign_in(&cursor_home(&settings, "cu-2"), "same");
    cx.update(|cx| SettingsHub::init_with(cx, &settings.0, Arc::new(MemoryCredentialStore::default())));
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let labels: Vec<Option<String>> = adapters
        .iter()
        .filter(|provider| provider.name() == "Cursor")
        .map(|provider| provider.account_label().map(str::to_owned))
        .collect();
    assert_eq!(labels, [Some("Current".to_owned())], "the live sign-in wins");
}

#[gpui_kit::test]
fn a_cursor_sign_in_that_cant_be_saved_says_so(cx: &mut TestAppContext) {
    let settings = TempSettings::new("cursor-save-fails", MANAGED_CURSOR);
    let fake = FakeCursor::new(cursor_fixture::Outcome::SignsIn("dev"));
    let handle = open_cursor_accounts(cx, &settings, &fake);
    let unsavable = Unsavable::new(&settings);
    click(cx, handle, "sign-in-cu-1");
    drop(unsavable);
    let error = label_of(cx, "cursor-sign-in-error").unwrap_or_default();
    assert!(error.starts_with("The sign-in couldn't be saved"), "{error}");
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
}

// OpenCode accounts on the Console's device approval (#102). The fake never reaches OpenCode or opens a browser.

mod opencode_fixture {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use codexbar_providers::opencode_console::{ConsoleCredential, SignInError};

    use crate::opencode_sign_in::{Approval, PendingApproval, SignInService};

    #[derive(Clone, Default)]
    pub enum Outcome {
        /// Approved for this workspace and user.
        SignsIn(&'static str, &'static str),
        Denied,
        #[default]
        Waits,
    }

    #[derive(Default)]
    pub struct State {
        pub outcome: Mutex<Outcome>,
        pub begun: AtomicUsize,
        pub cancel: Mutex<Option<Arc<AtomicBool>>>,
    }

    #[derive(Default, Clone)]
    pub struct FakeOpenCode(pub Arc<State>);

    impl FakeOpenCode {
        pub fn new(outcome: Outcome) -> Self {
            let fake = Self::default();
            *fake.0.outcome.lock().unwrap() = outcome;
            fake
        }
    }

    pub fn credential(workspace: &str, user: &str) -> ConsoleCredential {
        ConsoleCredential {
            access_token: format!("at-{workspace}"),
            refresh_token: format!("rt-{workspace}"),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            workspace_id: workspace.to_owned(),
            user_id: user.to_owned(),
        }
    }

    impl SignInService for FakeOpenCode {
        fn begin(&self, _: &AtomicBool) -> Result<Box<dyn PendingApproval>, SignInError> {
            self.0.begun.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Pending(self.0.clone())))
        }
    }

    struct Pending(Arc<State>);

    impl PendingApproval for Pending {
        fn approval(&self) -> Approval {
            Approval {
                code: Some("HSPH-FPQV".to_owned()),
                url: "https://opencode.ai/console/device?user_code=HSPH-FPQV".to_owned(),
            }
        }

        fn finish(self: Box<Self>, cancel: Arc<AtomicBool>) -> Result<ConsoleCredential, SignInError> {
            *self.0.cancel.lock().unwrap() = Some(cancel.clone());
            match self.0.outcome.lock().unwrap().clone() {
                Outcome::SignsIn(workspace, user) => Ok(credential(workspace, user)),
                Outcome::Denied => Err(SignInError::Denied),
                Outcome::Waits => {
                    assert!(!cancel.load(Ordering::SeqCst));
                    Err(SignInError::Cancelled)
                }
            }
        }
    }
}

use opencode_fixture::FakeOpenCode;

const CONSOLE_OPENCODE: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
      "authenticationMethod": "OAuth" } ] }"#;

fn open_opencode_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeOpenCode) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::opencode_sign_in::init_with(cx, Arc::new(fake)));
    let handle = open_settings_page(cx, settings, MemoryCredentialStore::default(), 1);
    // OpenCode Go is the sixth group; Settings renders only groups in view, so scroll it in.
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-5", cx)
    })
    .unwrap();
    cx.run_until_parked();
    handle
}

fn saved_console_sign_in(
    cx: &mut TestAppContext,
    id: &str,
) -> Option<codexbar_providers::opencode_console::ConsoleCredential> {
    cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), id))
        .ok()
        .flatten()
        .and_then(|secret| codexbar_providers::opencode_console::ConsoleCredential::from_secret(&secret))
}

#[gpui_kit::test]
fn an_opencode_account_signs_in_through_the_console_and_tracks_its_workspace(cx: &mut TestAppContext) {
    let settings = TempSettings::new("opencode-sign-in", CONSOLE_OPENCODE);
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::SignsIn("wrk_01ABC", "usr_1"));
    let handle = open_opencode_accounts(cx, &settings, &fake);
    assert_eq!(
        label_of(cx, "account-detail-oc-1").as_deref(),
        Some("OAuth · Not signed in")
    );
    click(cx, handle, "sign-in-oc-1");
    assert!(
        !exists(cx, handle, "opencode-sign-in-status"),
        "the dialog closes once signed in"
    );
    let record = saved_settings(&settings).accounts()[0].clone();
    assert_eq!(record.workspace_id.as_deref(), Some("wrk_01ABC"));
    assert_eq!(record.external_id.as_deref(), Some("usr_1"));
    let saved = saved_console_sign_in(cx, "oc-1").expect("the sign-in is kept for the account");
    assert_eq!(
        (saved.workspace_id.as_str(), saved.user_id.as_str()),
        ("wrk_01ABC", "usr_1")
    );
    assert_eq!(
        label_of(cx, "account-detail-oc-1").as_deref(),
        Some("OAuth · Workspace wrk_01ABC")
    );

    // The account reports under its own id, and no cookie account is added beside it.
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let opencode: Vec<_> = adapters.iter().filter(|a| a.name() == "OpenCode Go + Zen").collect();
    assert_eq!(opencode.len(), 1);
    assert_eq!(opencode[0].account_id(), Some("oc-1"));
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("oc-1").map(String::as_str), Some("oc-1"));

    // Signing out deletes CodexBar's copy and keeps the account bound to its workspace.
    click(cx, handle, "sign-out-oc-1");
    assert!(saved_console_sign_in(cx, "oc-1").is_none());
    assert_eq!(
        label_of(cx, "account-detail-oc-1").as_deref(),
        Some("OAuth · Workspace wrk_01ABC · Not signed in")
    );
    assert_eq!(
        saved_settings(&settings).accounts()[0].workspace_id.as_deref(),
        Some("wrk_01ABC")
    );
}

#[gpui_kit::test]
fn signing_an_opencode_account_in_again_cant_move_it_to_another_workspace(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-rebind",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC", "externalAccountId": "usr_1" } ] }"#,
    );
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::SignsIn("wrk_02OTHER", "usr_1"));
    let handle = open_opencode_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-oc-1");
    assert_eq!(
        label_of(cx, "opencode-sign-in-error").as_deref(),
        Some("This account tracks workspace wrk_01ABC. To track wrk_02OTHER, add another OpenCode account.")
    );
    assert!(saved_console_sign_in(cx, "oc-1").is_none(), "nothing is kept");

    press(cx, handle, "escape");
    *fake.0.outcome.lock().unwrap() = opencode_fixture::Outcome::SignsIn("wrk_01ABC", "usr_2");
    click(cx, handle, "sign-in-oc-1");
    assert_eq!(
        label_of(cx, "opencode-sign-in-error").as_deref(),
        Some("This account was signed in by a different OpenCode user. Add another account to track this one.")
    );
    assert!(saved_console_sign_in(cx, "oc-1").is_none());
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some("usr_1")
    );
}

#[gpui_kit::test]
fn an_opencode_workspace_already_added_is_not_added_twice(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-duplicate",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC", "externalAccountId": "usr_1" },
            { "id": "oc-2", "providerId": "OpenCodeGo", "displayLabel": "Second", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::SignsIn("wrk_01ABC", "usr_1"));
    let handle = open_opencode_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-oc-2");
    assert_eq!(
        label_of(cx, "opencode-sign-in-error").as_deref(),
        Some("Workspace wrk_01ABC is already added as “Team”.")
    );
    assert!(saved_console_sign_in(cx, "oc-2").is_none());
}

#[gpui_kit::test]
fn the_opencode_dialog_shows_the_code_and_cancels_when_closed(cx: &mut TestAppContext) {
    let settings = TempSettings::new("opencode-cancel", CONSOLE_OPENCODE);
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::Waits);
    let handle = open_opencode_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-oc-1");
    assert_eq!(
        label_of(cx, "opencode-sign-in-code").as_deref(),
        Some("Approval code HSPH-FPQV")
    );
    assert!(exists(cx, handle, "opencode-sign-in-open"));
    let cancel = fake.0.cancel.lock().unwrap().clone().unwrap();
    press(cx, handle, "escape");
    assert!(!exists(cx, handle, "opencode-sign-in-code"));
    assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(saved_settings(&settings).accounts()[0].workspace_id, None);
}

#[gpui_kit::test]
fn a_declined_opencode_approval_says_so_and_keeps_nothing(cx: &mut TestAppContext) {
    let settings = TempSettings::new("opencode-denied", CONSOLE_OPENCODE);
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::Denied);
    let handle = open_opencode_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-oc-1");
    assert_eq!(
        label_of(cx, "opencode-sign-in-error").as_deref(),
        Some("The approval was declined on the OpenCode page. Nothing was saved.")
    );
    assert!(saved_console_sign_in(cx, "oc-1").is_none());
    assert_eq!(saved_settings(&settings).accounts()[0].workspace_id, None);
}

#[gpui_kit::test]
fn a_new_opencode_account_starts_with_the_browser_approval(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-add",
        r#"{ "accountConfigurationVersion": 1, "accounts": [] }"#,
    );
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::Waits);
    let handle = open_opencode_accounts(cx, &settings, &fake);
    click(cx, handle, "add-OpenCodeGo");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    let record = &saved.accounts()[0];
    assert_eq!(record.method, codexbar_store::settings::AuthMethod::OAuth);
    assert_eq!(record.workspace_id, None, "the workspace comes from the sign-in");
    assert!(
        exists(cx, handle, "opencode-sign-in-status"),
        "the sign-in starts right away"
    );
    assert_eq!(fake.0.begun.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[gpui_kit::test]
fn an_opencode_cookie_account_keeps_its_legacy_dashboard_id(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-cookie",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "go-1", "providerId": "OpenCodeGo", "displayLabel": "Go", "enabled": true,
              "authenticationMethod": "BrowserSession", "workspaceId": "wrk_01ABC" } ] }"#,
    );
    let _handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let opencode: Vec<_> = adapters.iter().filter(|a| a.name() == "OpenCode Go + Zen").collect();
    assert_eq!(opencode.len(), 1);
    assert_eq!(
        opencode[0].account_id(),
        Some("opencode"),
        "the cookie account keeps its legacy dashboard id"
    );
}

#[gpui_kit::test]
fn an_opencode_workspace_a_cookie_account_tracks_is_not_added_again(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-cookie-duplicate",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "go-1", "providerId": "OpenCodeGo", "displayLabel": "Go", "enabled": true,
              "authenticationMethod": "BrowserSession", "workspaceId": "wrk_01ABC" },
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::SignsIn("wrk_01ABC", "usr_1"));
    let handle = open_opencode_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-oc-1");
    assert_eq!(
        label_of(cx, "opencode-sign-in-error").as_deref(),
        Some("Workspace wrk_01ABC is already added as “Go”.")
    );
    assert!(saved_console_sign_in(cx, "oc-1").is_none());
}

/// Picks "Browser session" in the open account dialog when OAuth, the method before it, is selected and the name
/// field has the focus. The open list starts on the selected method, so the first Down stays there.
fn choose_browser_session(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    press(cx, handle, "tab");
    for _ in 0..2 {
        press(cx, handle, "down");
    }
    press(cx, handle, "enter");
}

#[gpui_kit::test]
fn only_one_opencode_account_reads_a_cookie(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-one-cookie",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "go-1", "providerId": "OpenCodeGo", "displayLabel": "Go", "enabled": true,
              "authenticationMethod": "BrowserSession", "workspaceId": "wrk_01ABC" } ] }"#,
    );
    let handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    click(cx, handle, "add-OpenCodeGo");
    choose_browser_session(cx, handle);
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("Only one OpenCode Go account can use a dashboard cookie. Use OAuth to add another workspace.")
    );
    assert_eq!(saved_settings(&settings).accounts().len(), 1);
}

#[gpui_kit::test]
fn an_opencode_account_leaving_oauth_keeps_the_cookie_it_was_given(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-leave-oauth",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC", "externalAccountId": "usr_1" } ] }"#,
    );
    let handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    let sign_in = opencode_fixture::credential("wrk_01ABC", "usr_1").to_secret();
    cx.update(|cx| {
        codexbar_store::credentials::write_long(SettingsHub::global(cx).credentials().as_ref(), "oc-1", &sign_in)
    })
    .unwrap();
    click(cx, handle, "edit-oc-1");
    choose_browser_session(cx, handle);
    // The cookie field follows the method.
    press(cx, handle, "tab");
    type_text(cx, handle, "Fe26.2**new-cookie");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    assert_eq!(
        saved.accounts()[0].method,
        codexbar_store::settings::AuthMethod::BrowserSession
    );
    let stored =
        cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), "oc-1"));
    assert!(
        stored.ok().flatten().as_deref() == Some("Fe26.2**new-cookie"),
        "the new cookie is kept, not deleted with the old sign-in"
    );
}

#[gpui_kit::test]
fn a_cookie_account_for_a_workspace_an_oauth_account_tracks_is_refused(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-cookie-for-oauth-workspace",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC", "externalAccountId": "usr_1" } ] }"#,
    );
    let handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    click(cx, handle, "add-OpenCodeGo");
    choose_browser_session(cx, handle);
    // The cookie, then the workspace.
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    type_text(cx, handle, "wrk_01ABC");
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("Workspace wrk_01ABC is already added as “Team”.")
    );
    assert_eq!(saved_settings(&settings).accounts().len(), 1);
}

#[gpui_kit::test]
fn an_implicit_cookie_setup_keeps_running_beside_a_first_oauth_account(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-implicit-cookie",
        r#"{ "accountConfigurationVersion": 1, "openCodeGoWorkspaceId": "wrk_01OLD",
            "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let _handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    let implicit = codexbar_store::settings::legacy_id(codexbar_store::settings::names::OPENCODE_GO, "");
    cx.update(|cx| {
        SettingsHub::global(cx)
            .credentials()
            .write(&implicit, "Fe26.2**old-cookie")
    })
    .unwrap();
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let ids: Vec<Option<&str>> = adapters
        .iter()
        .filter(|a| a.name() == "OpenCode Go + Zen")
        .map(|a| a.account_id())
        .collect();
    assert_eq!(ids, [Some("oc-1"), Some("opencode")], "the cookie setup still runs");
}

fn keep_implicit_cookie(cx: &mut TestAppContext) {
    let implicit = codexbar_store::settings::legacy_id(codexbar_store::settings::names::OPENCODE_GO, "");
    cx.update(|cx| {
        SettingsHub::global(cx)
            .credentials()
            .write(&implicit, "Fe26.2**old-cookie")
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_switched_off_cookie_account_is_not_stood_in_for(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-disabled-cookie",
        r#"{ "accountConfigurationVersion": 1, "openCodeGoWorkspaceId": "wrk_01OLD", "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "go-1", "providerId": "OpenCodeGo", "displayLabel": "Old", "enabled": false,
              "authenticationMethod": "BrowserSession", "workspaceId": "wrk_01OLD" } ] }"#,
    );
    let _handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    keep_implicit_cookie(cx);
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let ids: Vec<Option<&str>> = adapters
        .iter()
        .filter(|a| a.name() == "OpenCode Go + Zen")
        .map(|a| a.account_id())
        .collect();
    assert_eq!(ids, [Some("oc-1")]);
}

#[gpui_kit::test]
fn the_implicit_cookie_workspace_is_not_added_again_through_oauth(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-implicit-duplicate",
        r#"{ "accountConfigurationVersion": 1, "openCodeGoWorkspaceId": "wrk_01ABC", "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::SignsIn("wrk_01ABC", "usr_1"));
    let handle = open_opencode_accounts(cx, &settings, &fake);
    keep_implicit_cookie(cx);
    click(cx, handle, "sign-in-oc-1");
    assert_eq!(
        label_of(cx, "opencode-sign-in-error").as_deref(),
        Some("Workspace wrk_01ABC is already shown through the dashboard-cookie setup.")
    );
    assert!(saved_console_sign_in(cx, "oc-1").is_none());
}

/// A cookie account migrated from the single-account settings keeps the implicit account's id. Switched to OAuth, it
/// is that setup made explicit: its leftover cookie must not count as a second setup for the same workspace (#190).
#[gpui_kit::test]
fn a_migrated_cookie_account_switched_to_oauth_signs_in(cx: &mut TestAppContext) {
    let implicit = codexbar_store::settings::legacy_id(codexbar_store::settings::names::OPENCODE_GO, "");
    let json = format!(
        r#"{{ "accountConfigurationVersion": 1, "openCodeGoWorkspaceId": "wrk_01ABC", "accounts": [
            {{ "id": "{implicit}", "providerId": "OpenCodeGo", "displayLabel": "OpenCodeGo", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC", "legacyCardKey": "OpenCodeGo" }} ] }}"#
    );
    let settings = TempSettings::new("opencode-migrated-oauth", &json);
    let fake = FakeOpenCode::new(opencode_fixture::Outcome::SignsIn("wrk_01ABC", "usr_1"));
    let handle = open_opencode_accounts(cx, &settings, &fake);
    // The cookie the account used before the switch is still under its id.
    keep_implicit_cookie(cx);
    click(cx, handle, format!("sign-in-{implicit}"));
    assert_eq!(
        label_of(cx, "opencode-sign-in-error"),
        None,
        "its own cookie is no second setup"
    );
    let saved = saved_console_sign_in(cx, &implicit).expect("the sign-in is kept");
    assert_eq!(saved.workspace_id, "wrk_01ABC");
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let ids: Vec<Option<String>> = adapters
        .iter()
        .filter(|a| a.name() == "OpenCode Go + Zen")
        .map(|a| a.account_id().map(str::to_owned))
        .collect();
    assert_eq!(
        ids,
        [Some(implicit)],
        "no second row stands in for the account's own cookie"
    );
}

#[gpui_kit::test]
fn a_cookie_that_cant_be_saved_with_the_account_gives_the_sign_in_back(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "opencode-cookie-rollback",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "oc-1", "providerId": "OpenCodeGo", "displayLabel": "Team", "enabled": true,
              "authenticationMethod": "OAuth", "workspaceId": "wrk_01ABC", "externalAccountId": "usr_1" } ] }"#,
    );
    let handle = open_opencode_accounts(cx, &settings, &FakeOpenCode::default());
    let sign_in = opencode_fixture::credential("wrk_01ABC", "usr_1").to_secret();
    cx.update(|cx| {
        codexbar_store::credentials::write_long(SettingsHub::global(cx).credentials().as_ref(), "oc-1", &sign_in)
    })
    .unwrap();
    click(cx, handle, "edit-oc-1");
    choose_browser_session(cx, handle);
    press(cx, handle, "tab");
    type_text(cx, handle, "Fe26.2**new-cookie");
    let unsavable = Unsavable::new(&settings);
    click(cx, handle, "account-save");
    drop(unsavable);
    assert!(label_of(cx, "account-error").is_some(), "the save failed");
    let saved = saved_console_sign_in(cx, "oc-1").expect("the OAuth account keeps its sign-in");
    assert_eq!(saved.workspace_id, "wrk_01ABC");
}

// Greptile (#103): review activity is a count, never a bar or a percentage.

#[gpui_kit::test]
fn a_greptile_row_shows_completed_reviews_as_a_count(cx: &mut TestAppContext) {
    let settings = TempSettings::new("greptile-row", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    assert!(
        label(cx, handle, "provider-badge-greptile").is_some(),
        "the table shows the account"
    );
    assert_eq!(
        label(cx, handle, "used-greptile").as_deref(),
        Some("Completed reviews: 37")
    );
    assert_eq!(label(cx, handle, "progress-cell-greptile").as_deref(), Some("No bar"));
    assert!(label(cx, handle, "severity-tag-greptile").is_none(), "no pill");
}

#[gpui_kit::test]
fn a_greptile_account_reads_with_its_own_key_under_its_own_id(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "greptile-accounts",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gr-1", "providerId": "Greptile", "displayLabel": "Acme", "enabled": true,
              "authenticationMethod": "ApiKey" },
            { "id": "gr-2", "providerId": "Greptile", "displayLabel": "Side", "enabled": false,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let greptile: Vec<_> = adapters.iter().filter(|a| a.name() == "Greptile").collect();
    assert_eq!(greptile.len(), 1, "only the enabled account");
    assert_eq!(greptile[0].account_id(), Some("gr-1"));
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("gr-1").map(String::as_str), Some("gr-1"));
}

// Greptile runs only for an enabled account (#192): the environment key never switches it on by itself. The key is
// supplied through the hub's lookup, so neither the host's real GREPTILE_API_KEY nor its secret store takes part.

fn greptile_adapters(cx: &mut TestAppContext) -> Vec<Option<String>> {
    cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)))
        .iter()
        .filter(|a| a.name() == "Greptile")
        .map(|a| a.account_id().map(str::to_owned))
        .collect()
}

fn greptile_key_in_environment(cx: &mut TestAppContext, set: bool) {
    cx.update(|cx| {
        SettingsHub::use_environment(cx, move |name| {
            (set && name == "GREPTILE_API_KEY").then(|| "grp-env-dummy".to_owned())
        })
    });
}

#[gpui_kit::test]
fn greptile_stays_off_until_an_account_is_added_even_with_the_environment_key(cx: &mut TestAppContext) {
    let settings = TempSettings::new("greptile-off", "{}");
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    for set in [true, false] {
        greptile_key_in_environment(cx, set);
        assert!(
            greptile_adapters(cx).is_empty(),
            "no account, key in environment: {set}"
        );
    }
}

#[gpui_kit::test]
fn a_disabled_greptile_account_stays_off_with_the_environment_key(cx: &mut TestAppContext) {
    let disabled_account = TempSettings::new(
        "greptile-disabled-account",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gr-1", "providerId": "Greptile", "displayLabel": "Acme", "enabled": false,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let _handle = open_settings_page(cx, &disabled_account, MemoryCredentialStore::default(), 1);
    greptile_key_in_environment(cx, true);
    assert!(greptile_adapters(cx).is_empty(), "a switched-off account");
    greptile_key_in_environment(cx, false);
}

#[gpui_kit::test]
fn a_switched_off_greptile_provider_stays_off_with_the_environment_key(cx: &mut TestAppContext) {
    // The provider's own switch off (as the settings file keeps it), with a record under it that is on.
    let disabled_provider = TempSettings::new(
        "greptile-disabled-provider",
        r#"{ "accountConfigurationVersion": 1, "providers": { "Greptile": { "enabled": false } }, "accounts": [
            { "id": "gr-1", "providerId": "Greptile", "displayLabel": "Acme", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let _handle = open_settings_page(cx, &disabled_provider, MemoryCredentialStore::default(), 1);
    greptile_key_in_environment(cx, true);
    assert!(greptile_adapters(cx).is_empty(), "a switched-off provider");
    greptile_key_in_environment(cx, false);
}

#[gpui_kit::test]
fn an_enabled_greptile_account_uses_the_environment_key_only_while_it_has_none_saved(cx: &mut TestAppContext) {
    use codexbar_store::credentials::SecretSource;
    let settings = TempSettings::new(
        "greptile-enabled-env",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gr-1", "providerId": "Greptile", "displayLabel": "Acme", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    greptile_key_in_environment(cx, true);
    assert_eq!(
        greptile_adapters(cx),
        [Some("gr-1".to_owned())],
        "the enabled account runs"
    );
    let record = cx.update(|cx| SettingsHub::global(cx).settings().accounts()[0].clone());
    let source = |cx: &mut TestAppContext| cx.update(|cx| SettingsHub::global(cx).secret_for(&record).1);
    assert!(
        matches!(source(cx), SecretSource::Environment("GREPTILE_API_KEY")),
        "the variable stands in while no key is saved"
    );
    cx.update(|cx| SettingsHub::global(cx).credentials().write("gr-1", "grp-saved-dummy"))
        .unwrap();
    assert!(
        matches!(source(cx), SecretSource::CredentialManager),
        "a saved key keeps precedence"
    );
    assert_eq!(greptile_adapters(cx), [Some("gr-1".to_owned())]);
    greptile_key_in_environment(cx, false);
}

/// `open_live` with fakes that follow the account settings, as the real factory does: an adapter for a configured
/// account is built only while that record exists and is switched on and its provider is on.
fn open_live_configured(
    cx: &mut TestAppContext,
    settings: &TempSettings,
    providers: Vec<Arc<FakeProvider>>,
) -> Entity<Dashboard> {
    let factory: crate::dashboard::ProviderFactory = Arc::new(move |hub: &SettingsHub| {
        providers
            .iter()
            .filter(|provider| {
                provider.account_id().is_none_or(|id| {
                    hub.settings()
                        .accounts()
                        .iter()
                        .any(|record| record.id == id && record.enabled && hub.settings().is_enabled(&record.provider))
                })
            })
            .map(|provider| provider.clone() as Arc<dyn UsageProvider>)
            .collect()
    });
    open_live_factory(cx, settings, factory, MemoryCredentialStore::default())
}

const ONE_GREPTILE: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "gr-1", "providerId": "Greptile", "displayLabel": "Acme", "enabled": true,
      "authenticationMethod": "ApiKey" } ] }"#;

#[gpui_kit::test]
fn switching_a_greptile_account_off_clears_its_row_and_banner_and_a_pending_refresh_cant_bring_them_back(
    cx: &mut TestAppContext,
) {
    let settings = TempSettings::new("greptile-switch-off", ONE_GREPTILE);
    let acme = FakeProvider::for_account(Provider::Greptile, "gr-1", None).failing_with(ProviderError::Expired {
        hint: "Enter a new key.",
    });
    let dashboard = open_live_configured(cx, &settings, vec![acme.clone()]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(ids(cx, &dashboard), vec!["gr-1"], "the failed account has a row");
    assert!(visible(cx, handle, "retry-Greptile-gr-1"), "and a failure banner");

    // Switched off while a refresh is running: neither the row nor the banner may come back with its results.
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    let switch = |cx: &mut TestAppContext, on: bool| {
        cx.update(|cx| {
            SettingsHub::update(cx, |settings| {
                let record = settings.accounts().iter().find(|a| a.id == "gr-1").cloned().unwrap();
                settings.upsert(codexbar_store::settings::AccountRecord { enabled: on, ..record })
            })
        })
        .unwrap();
    };
    switch(cx, false);
    assert!(ids(cx, &dashboard).is_empty(), "gone at once");
    cx.run_until_parked();
    assert!(
        ids(cx, &dashboard).is_empty(),
        "the pending refresh's results are dropped"
    );
    assert!(cx.update(|cx| dashboard.read(cx).failed_providers()).is_empty());
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(!visible(cx, handle, "retry-Greptile-gr-1"), "no banner");
    let fetched_while_off = acme.calls();
    refresh(cx, &dashboard);
    assert_eq!(acme.calls(), fetched_while_off, "a switched-off account isn't fetched");

    // Switched on again, it is fetched at once (no Refresh now, no automatic refresh needed) and shown as before.
    switch(cx, true);
    cx.run_until_parked();
    assert_eq!(acme.calls(), fetched_while_off + 1, "switching on fetches the account");
    assert_eq!(ids(cx, &dashboard), vec!["gr-1"]);
}

#[gpui_kit::test]
fn removing_a_greptile_account_during_a_refresh_keeps_it_gone(cx: &mut TestAppContext) {
    let settings = TempSettings::new("greptile-remove", ONE_GREPTILE);
    let acme = FakeProvider::for_account(Provider::Greptile, "gr-1", Some(0.3));
    let dashboard = open_live_configured(cx, &settings, vec![acme]);
    cx.run_until_parked();
    assert_eq!(ids(cx, &dashboard), vec!["gr-1"]);

    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.refresh(cx)));
    cx.update(|cx| {
        SettingsHub::update(cx, |settings| {
            settings.remove("gr-1");
            Ok(())
        })
    })
    .unwrap();
    assert!(ids(cx, &dashboard).is_empty(), "gone at once");
    cx.run_until_parked();
    assert!(
        ids(cx, &dashboard).is_empty(),
        "the pending refresh's result doesn't restore it"
    );
    // SFL round 3 on #344: the removal took the adapter away too, so the pending refresh's samples, recorded after the
    // removal deleted the history, are deleted again before its result is dropped.
    assert_eq!(history_points(cx, &dashboard, "gr-1", "weekly"), 0, "nor its history");
    refresh(cx, &dashboard);
    assert!(ids(cx, &dashboard).is_empty(), "nor does the next refresh");
    let saved = codexbar_store::snapshots::load_snapshots(&settings.0);
    assert!(
        saved.iter().all(|account| account.id().as_str() != "gr-1"),
        "not kept for a restart either"
    );
}

// GitHub Billing (#104): its own GitHub CLI sign-in, checked against the chosen owner's billing before it is kept.

fn open_billing_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeGitHub) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::github_sign_in::init_with(cx, Arc::new(fake)));
    let handle = open_settings_page(cx, settings, MemoryCredentialStore::default(), 1);
    // GitHub Billing is the tenth group; Settings renders only groups in view, so scroll it in.
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-9", cx)
    })
    .unwrap();
    cx.run_until_parked();
    handle
}

fn stored_token(cx: &mut TestAppContext, id: &str) -> Option<String> {
    cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), id))
        .ok()
        .flatten()
}

const OWN_BILLING: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Mine", "enabled": true,
      "authenticationMethod": "OAuth" } ] }"#;

#[gpui_kit::test]
fn a_billing_account_signs_in_for_its_own_billing_with_the_user_scope(cx: &mut TestAppContext) {
    let settings = TempSettings::new("billing-own", OWN_BILLING);
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_billing_accounts(cx, &settings, &fake);
    assert_eq!(
        label_of(cx, "account-detail-gb-1").as_deref(),
        Some("OAuth · Own billing · Not signed in")
    );
    click(cx, handle, "sign-in-gb-1");
    assert_eq!(*fake.0.scopes.lock().unwrap(), ["user"]);
    assert_eq!(
        *fake.0.billing_checks.lock().unwrap(),
        [("gho_token_for_octocat".to_owned(), None)],
        "the token is checked against the user's own billing before it is kept"
    );
    assert!(
        !exists(cx, handle, "github-sign-in-status"),
        "the dialog closes once signed in"
    );
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some("octocat")
    );
    assert!(stored_token(cx, "gb-1").as_deref() == Some("gho_token_for_octocat"));
    assert_eq!(
        label_of(cx, "account-detail-gb-1").as_deref(),
        Some("OAuth · Own billing · octocat")
    );
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let billing: Vec<_> = adapters.iter().filter(|a| a.name() == "GitHub Billing").collect();
    assert_eq!(billing.len(), 1);
    assert_eq!(billing[0].account_id(), Some("gb-1"));
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("gb-1").map(String::as_str), Some("gb-1"));
}

#[gpui_kit::test]
fn an_organizations_billing_asks_for_no_extra_scope_and_is_checked_for_that_organization(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "billing-org",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Acme", "enabled": true,
              "authenticationMethod": "OAuth", "githubBillingOrganization": "acme" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_billing_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gb-1");
    assert!(fake.0.scopes.lock().unwrap().is_empty());
    assert_eq!(
        *fake.0.billing_checks.lock().unwrap(),
        [("gho_token_for_octocat".to_owned(), Some("acme".to_owned()))]
    );
    assert_eq!(
        label_of(cx, "account-detail-gb-1").as_deref(),
        Some("OAuth · acme (organization) · octocat")
    );
}

#[gpui_kit::test]
fn a_sign_in_that_cant_read_the_owners_billing_keeps_nothing(cx: &mut TestAppContext) {
    let settings = TempSettings::new("billing-refused", OWN_BILLING);
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    *fake.0.billing_refusal.lock().unwrap() = Some("This GitHub sign-in can't read that owner's billing.".to_owned());
    let handle = open_billing_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gb-1");
    assert_eq!(
        label_of(cx, "github-sign-in-error").as_deref(),
        Some("This GitHub sign-in can't read that owner's billing.")
    );
    assert_eq!(stored_token(cx, "gb-1"), None);
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
}

#[gpui_kit::test]
fn one_billing_account_per_owner_and_a_copilot_account_is_no_conflict(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "billing-duplicate",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-1", "providerId": "Copilot", "displayLabel": "Copilot", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "octocat" },
            { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth" },
            { "id": "gb-2", "providerId": "GitHubBilling", "displayLabel": "Again", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_billing_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gb-1");
    assert!(
        stored_token(cx, "gb-1").is_some(),
        "the Copilot account for the same user is no conflict"
    );
    click(cx, handle, "sign-in-gb-2");
    assert_eq!(
        label_of(cx, "github-sign-in-error").as_deref(),
        Some("octocat's billing is already added as “Mine”.")
    );
    assert_eq!(stored_token(cx, "gb-2"), None);
}

#[gpui_kit::test]
fn following_another_owner_drops_the_old_sign_in_and_signs_in_again(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "billing-owner-change",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "octocat" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::Waits);
    let handle = open_billing_accounts(cx, &settings, &fake);
    cx.update(|cx| {
        codexbar_store::credentials::write_long(SettingsHub::global(cx).credentials().as_ref(), "gb-1", "gho_old")
    })
    .unwrap();
    click(cx, handle, "edit-gb-1");
    // Name, method, then the organization.
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    type_text(cx, handle, "acme");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    assert_eq!(
        saved.accounts().len(),
        1,
        "the account is replaced, not added beside the old one"
    );
    let account = &saved.accounts()[0];
    assert_ne!(
        account.id, "gb-1",
        "a new id, so the old owner's history and last result are deleted with the old one"
    );
    assert_eq!(account.label, "Mine");
    assert_eq!(account.billing_organization.as_deref(), Some("acme"));
    assert_eq!(account.external_id, None);
    assert_eq!(stored_token(cx, "gb-1"), None, "the old token goes");
    assert!(exists(cx, handle, "github-sign-in-status"), "a new sign-in starts");
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert!(!owned.contains_key("gb-1"), "the old id owns nothing any more");
}

#[gpui_kit::test]
fn an_owner_change_that_cant_be_saved_keeps_the_old_sign_in(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "billing-owner-change-fails",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "octocat" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::Waits);
    let handle = open_billing_accounts(cx, &settings, &fake);
    cx.update(|cx| {
        codexbar_store::credentials::write_long(SettingsHub::global(cx).credentials().as_ref(), "gb-1", "gho_old")
    })
    .unwrap();
    click(cx, handle, "edit-gb-1");
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    type_text(cx, handle, "acme");
    let unsavable = Unsavable::new(&settings);
    click(cx, handle, "account-save");
    drop(unsavable);
    assert!(label_of(cx, "account-error").is_some(), "the save failed");
    let saved = saved_settings(&settings);
    assert_eq!(saved.accounts()[0].id, "gb-1");
    assert_eq!(saved.accounts()[0].billing_organization, None);
    assert!(
        stored_token(cx, "gb-1").as_deref() == Some("gho_old"),
        "the account still follows its owner, so it keeps that owner's sign-in"
    );
    assert!(!exists(cx, handle, "github-sign-in-status"), "no sign-in starts");
}

#[gpui_kit::test]
fn a_personal_billing_account_signed_in_under_another_login_starts_afresh(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "billing-other-user",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "hubot" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_billing_accounts(cx, &settings, &fake);
    cx.update(|cx| {
        codexbar_store::credentials::write_long(SettingsHub::global(cx).credentials().as_ref(), "gb-1", "gho_hubot")
    })
    .unwrap();
    click(cx, handle, "sign-in-gb-1");
    assert!(
        !exists(cx, handle, "github-sign-in-status"),
        "signing in again recovers the account, whatever its login is now"
    );
    let saved = saved_settings(&settings);
    assert_eq!(saved.accounts().len(), 1, "replaced, not added beside");
    let account = &saved.accounts()[0];
    assert_ne!(
        account.id, "gb-1",
        "a new id, so hubot's history is deleted rather than shown as octocat's"
    );
    assert_eq!(account.label, "Mine");
    assert_eq!(account.external_id.as_deref(), Some("octocat"));
    assert!(stored_token(cx, &account.id).as_deref() == Some("gho_token_for_octocat"));
    assert_eq!(stored_token(cx, "gb-1"), None, "the old login's token goes");
}

#[gpui_kit::test]
fn the_same_user_signing_in_again_keeps_the_account(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "billing-same-user",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gb-1", "providerId": "GitHubBilling", "displayLabel": "Mine", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "OctoCat" } ] }"#,
    );
    let fake = FakeGitHub::new(github_fixture::Outcome::SignsIn("octocat"));
    let handle = open_billing_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gb-1");
    assert_eq!(saved_settings(&settings).accounts()[0].id, "gb-1");
    assert!(stored_token(cx, "gb-1").as_deref() == Some("gho_token_for_octocat"));
}

// #254: the Settings action delegates Antigravity auth, never a controlled Google-cookie browser.
mod gemini_fixture {
    use super::*;
    use crate::gemini_sign_in::{PendingSignIn, SignInService};
    use std::path::{Path, PathBuf};
    #[derive(Default)]
    pub struct State {
        pub outcome: Mutex<Option<Result<(), String>>>,
        pub launch_error: Mutex<Option<String>>,
        pub checks: AtomicUsize,
        pub opens: Mutex<Vec<PathBuf>>,
        pub closes: AtomicUsize,
        pub finished: std::sync::atomic::AtomicBool,
    }
    #[derive(Default, Clone)]
    pub struct FakeGemini(pub Arc<State>);
    struct Pending(Arc<State>);
    impl PendingSignIn for Pending {
        fn finished(&mut self) -> bool {
            self.0.finished.load(Ordering::SeqCst)
        }
    }
    impl Drop for Pending {
        fn drop(&mut self) {
            self.0.closes.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl SignInService for FakeGemini {
        fn check(&self) -> Result<(), String> {
            self.0.checks.fetch_add(1, Ordering::SeqCst);
            self.0
                .outcome
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Err("Sign in to the Antigravity CLI, then check again.".into()))
        }
        fn open(&self, dir: &Path) -> Result<Box<dyn PendingSignIn>, String> {
            if let Some(error) = self.0.launch_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.0.opens.lock().unwrap().push(dir.to_owned());
            self.0.finished.store(false, Ordering::SeqCst);
            Ok(Box::new(Pending(self.0.clone())))
        }
    }
}
use gemini_fixture::FakeGemini;
const GEMINI_ACCOUNT: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "gm-1", "providerId": "Gemini", "displayLabel": "Personal", "enabled": true,
      "authenticationMethod": "BrowserSession" } ] }"#;
fn open_gemini_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeGemini) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::gemini_sign_in::init_with(cx, Arc::new(fake)));
    let handle = open_settings_page(cx, settings, MemoryCredentialStore::default(), 1);
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-10", cx)
    })
    .unwrap();
    cx.run_until_parked();
    handle
}
fn gemini_session(cx: &mut TestAppContext, key: &str) -> Option<codexbar_providers::gemini_apps::AppsSession> {
    cx.update(|cx| codexbar_store::credentials::read_long(SettingsHub::global(cx).credentials().as_ref(), key))
        .ok()
        .flatten()
        .and_then(|secret| codexbar_providers::gemini_apps::AppsSession::from_secret(&secret))
}
fn keep_gemini_session(cx: &mut TestAppContext) {
    let session = codexbar_providers::gemini_apps::AppsSession {
        psid: "old-private-session".into(),
        psidts: None,
    };
    cx.update(|cx| {
        codexbar_store::credentials::write_long(
            SettingsHub::global(cx).credentials().as_ref(),
            "gm-1:gemini-apps",
            &session.to_secret(),
        )
    })
    .unwrap();
}

#[gpui_kit::test]
fn antigravity_connect_does_not_launch_the_gemini_apps_cookie_browser(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-no-google-cdp", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    *fake.0.outcome.lock().unwrap() = Some(Ok(()));
    let handle = open_gemini_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gm-1");
    assert_eq!(
        fake.0.checks.load(Ordering::SeqCst),
        1,
        "verify the existing local session through the CLI"
    );
    assert!(fake.0.opens.lock().unwrap().is_empty(), "reuse needs no sign-in window");
    assert!(!settings.0.join("gemini").exists(), "no disposable browser profile");
    assert!(saved_settings(&settings).accounts()[0].gemini_coding);
    assert!(
        gemini_session(cx, "gm-1:gemini-apps").is_none(),
        "OAuth is not a website cookie"
    );
    assert_eq!(
        label_of(cx, "account-detail-gm-1").as_deref(),
        Some("Antigravity CLI coding quotas enabled")
    );
}

#[gpui_kit::test]
fn antigravity_consent_is_explicit_and_verified_without_replacing_apps_or_identity(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-handoff", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    let handle = open_gemini_accounts(cx, &settings, &fake);
    keep_gemini_session(cx);
    click(cx, handle, "sign-in-gm-1");
    assert!(!saved_settings(&settings).accounts()[0].gemini_coding);
    assert!(
        fake.0.opens.lock().unwrap().is_empty(),
        "failed checks do not open consent automatically"
    );
    assert!(
        label_of(cx, "gemini-apps-limitation")
            .unwrap()
            .contains("OAuth cannot supply website cookies")
    );
    click(cx, handle, "antigravity-open-cli");
    assert_eq!(
        fake.0.opens.lock().unwrap().as_slice(),
        std::slice::from_ref(&settings.0)
    );
    assert!(
        label_of(cx, "gemini-sign-in-status")
            .unwrap()
            .contains("default system browser")
    );
    assert!(
        !saved_settings(&settings).accounts()[0].gemini_coding,
        "a launched terminal is not authentication success"
    );
    *fake.0.outcome.lock().unwrap() = Some(Ok(()));
    click(cx, handle, "antigravity-check");
    assert!(!exists(cx, handle, "gemini-sign-in-status"));
    assert_eq!(fake.0.closes.load(Ordering::SeqCst), 1, "close only the owned CLI");
    let stored = saved_settings(&settings);
    let record = &stored.accounts()[0];
    assert_eq!(record.id, "gm-1");
    assert_eq!(record.label, "Personal");
    assert!(record.gemini_coding);
    assert_eq!(
        gemini_session(cx, "gm-1:gemini-apps").unwrap().psid,
        "old-private-session"
    );
    click(cx, handle, "sign-out-gm-1");
    assert!(!saved_settings(&settings).accounts()[0].gemini_coding);
    assert!(
        gemini_session(cx, "gm-1:gemini-apps").is_some(),
        "disconnect leaves saved Apps credentials alone"
    );
    click(cx, handle, "forget-apps-gm-1");
    assert!(gemini_session(cx, "gm-1:gemini-apps").is_none());
    assert_eq!(saved_settings(&settings).accounts().len(), 1);
}

#[gpui_kit::test]
fn cancelling_antigravity_closes_its_cli_and_preserves_saved_sessions(cx: &mut TestAppContext) {
    use gpui_kit::component::WindowExt as _;
    let settings = TempSettings::new("antigravity-cancel", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    let handle = open_gemini_accounts(cx, &settings, &fake);
    keep_gemini_session(cx);
    click(cx, handle, "sign-in-gm-1");
    click(cx, handle, "antigravity-open-cli");
    cx.update_window(handle, |_, window, cx| window.close_dialog(cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(fake.0.closes.load(Ordering::SeqCst), 1);
    assert!(!saved_settings(&settings).accounts()[0].gemini_coding);
    assert!(gemini_session(cx, "gm-1:gemini-apps").is_some());
    click(cx, handle, "sign-in-gm-1");
    assert!(
        exists(cx, handle, "gemini-sign-in-status"),
        "a cancelled dialog releases its connection slot"
    );
}

#[gpui_kit::test]
fn antigravity_timeout_closes_the_cli_without_connecting(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-timeout", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    let handle = open_gemini_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gm-1");
    click(cx, handle, "antigravity-open-cli");
    cx.executor().advance_clock(std::time::Duration::from_secs(601));
    cx.run_until_parked();
    assert!(label_of(cx, "gemini-sign-in-error").unwrap().contains("timed out"));
    assert_eq!(fake.0.closes.load(Ordering::SeqCst), 1);
    assert!(!saved_settings(&settings).accounts()[0].gemini_coding);
}

#[gpui_kit::test]
fn antigravity_launch_and_check_failures_stay_actionable(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-errors", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    *fake.0.launch_error.lock().unwrap() = Some("Install the Antigravity CLI (agy), then try again.".into());
    let handle = open_gemini_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gm-1");
    click(cx, handle, "antigravity-open-cli");
    assert!(
        label_of(cx, "gemini-sign-in-error")
            .unwrap()
            .contains("Install the Antigravity CLI")
    );
    assert!(!saved_settings(&settings).accounts()[0].gemini_coding);
}

#[gpui_kit::test]
fn an_exited_antigravity_cli_can_be_relaunched_after_a_failed_check(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-retry-exit", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    let handle = open_gemini_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gm-1");
    click(cx, handle, "antigravity-open-cli");
    click(cx, handle, "antigravity-check");
    assert_eq!(
        fake.0.closes.load(Ordering::SeqCst),
        0,
        "an early failed check must keep active consent open"
    );
    click(cx, handle, "antigravity-open-cli");
    assert_eq!(fake.0.opens.lock().unwrap().len(), 1, "do not duplicate a live CLI");
    fake.0.finished.store(true, Ordering::SeqCst);
    click(cx, handle, "antigravity-check");
    assert!(!saved_settings(&settings).accounts()[0].gemini_coding);
    click(cx, handle, "antigravity-open-cli");
    assert_eq!(
        fake.0.opens.lock().unwrap().len(),
        2,
        "retry without cancelling the dialog"
    );
    assert_eq!(
        fake.0.closes.load(Ordering::SeqCst),
        1,
        "release only the completed CLI handle"
    );
}

#[gpui_kit::test]
fn closing_antigravity_cli_automatically_rechecks_and_connects(cx: &mut TestAppContext) {
    let connected = r#"{ "accountConfigurationVersion": 1, "accounts": [
        { "id": "gm-1", "providerId": "Gemini", "displayLabel": "Personal", "enabled": true,
          "authenticationMethod": "Automatic", "geminiCodingFromCli": true } ] }"#;
    let settings = TempSettings::new("antigravity-auto-check", connected);
    let fake = FakeGemini::default();
    let handle = open_gemini_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gm-1");
    click(cx, handle, "antigravity-open-cli");
    *fake.0.outcome.lock().unwrap() = Some(Ok(()));
    fake.0.finished.store(true, Ordering::SeqCst);
    cx.executor().advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        !exists(cx, handle, "gemini-sign-in-status"),
        "closing the CLI after signing in automatically verifies and closes the dialog"
    );
    assert_eq!(fake.0.closes.load(Ordering::SeqCst), 1);
    assert!(saved_settings(&settings).accounts()[0].gemini_coding);
    assert_eq!(cx.update(|cx| SettingsHub::sign_ins(cx, "gm-1")), 1);
}

#[gpui_kit::test]
fn closing_antigravity_cli_without_signing_in_reenables_relaunch(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-auto-reenable", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    let handle = open_gemini_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gm-1");
    click(cx, handle, "antigravity-open-cli");
    fake.0.finished.store(true, Ordering::SeqCst);
    cx.executor().advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(exists(cx, handle, "gemini-sign-in-error"));
    click(cx, handle, "antigravity-open-cli");
    assert_eq!(
        fake.0.opens.lock().unwrap().len(),
        2,
        "closing the CLI releases the launch button without a manual Check connection click"
    );
    assert_eq!(fake.0.closes.load(Ordering::SeqCst), 1);
}

#[gpui_kit::test]
fn focused_stale_account_shows_failure_and_direct_reconnect_action(cx: &mut TestAppContext) {
    use gpui_kit::component::WindowExt as _;
    let settings = TempSettings::new(
        "focused-stale-reconnect",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gm-1", "providerId": "Gemini", "displayLabel": "Personal", "enabled": true,
              "authenticationMethod": "Automatic", "geminiCodingFromCli": true },
            { "id": "cl-1", "providerId": "Claude", "displayLabel": "Claude", "enabled": true,
              "authenticationMethod": "Automatic" } ] }"#,
    );
    let cli = Arc::new(FakeCliSignIn::default());
    let fake_gemini = FakeGemini::default();
    let gemini = FakeProvider::for_account(Provider::Gemini, "gm-1", None).failing_with(ProviderError::NotSignedIn {
        hint: "Sign in to the Antigravity CLI.",
    });
    gemini.set(Some(0.2));
    let claude = FakeProvider::for_account(Provider::Claude, "cl-1", None).failing_with(ProviderError::Expired {
        hint: "Open Claude Code once to renew the sign-in.",
    });
    claude.set(Some(0.3));
    let dashboard = open_live(cx, &settings, vec![gemini.clone(), claude.clone()]);
    cx.update(|cx| {
        crate::sign_in_help::init_with(cx, cli.clone());
        crate::gemini_sign_in::init_with(cx, Arc::new(fake_gemini.clone()));
    });
    cx.run_until_parked();
    // Both become stale on the next refresh.
    gemini.set(None);
    claude.set(None);
    cx.update(SettingsHub::request_refresh);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // Focus Gemini and reconnect directly from the focused panel.
    let gemini_row = cx
        .update(|cx| dashboard.read(cx).account_ids())
        .iter()
        .position(|id| id == "gm-1")
        .unwrap();
    cx.update(|cx| dashboard.update(cx, |d, cx| d.select_row(gemini_row, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let callout = label(cx, handle, "focused-failure-Gemini-gm-1").unwrap_or_default();
    assert!(
        callout.contains("Last known usage") && callout.contains("Not signed in"),
        "focused stale callout explains staleness: {callout}"
    );
    click(cx, handle, "focused-sign-in-Gemini-gm-1");
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        exists(cx, handle, "gemini-sign-in-status"),
        "focused Gemini reconnect opens the Antigravity dialog"
    );
    cx.update_window(handle, |_, window, cx| window.close_dialog(cx))
        .unwrap();
    cx.run_until_parked();

    // Focus Claude and sign in with Claude Code directly from the focused panel.
    let claude_row = cx
        .update(|cx| dashboard.read(cx).account_ids())
        .iter()
        .position(|id| id == "cl-1")
        .unwrap();
    cx.update(|cx| dashboard.update(cx, |d, cx| d.select_row(claude_row, cx)));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(visible(cx, handle, "focused-cli-sign-in-Claude-cl-1"));
    claude.set(Some(0.4));
    click(cx, handle, "focused-cli-sign-in-Claude-cl-1");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![codexbar_providers::cli_sign_in::Cli::Claude]
    );
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        !visible(cx, handle, "focused-failure-Claude-cl-1"),
        "focused failure callout clears once Claude recovers"
    );
}

#[gpui_kit::test]
fn settings_accounts_runs_cli_sign_in_for_cli_accounts_and_default_rows(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "settings-cli-sign-in",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cl-1", "providerId": "Claude", "displayLabel": "Claude", "enabled": true,
              "authenticationMethod": "Automatic" },
            { "id": "cp-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "alice" } ] }"#,
    );
    let cli = Arc::new(FakeCliSignIn::default());
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));

    // Default Codex group (no explicit account record, enabled by default): offers CLI sign-in.
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-0", cx)
    })
    .unwrap();
    cx.run_until_parked();
    let before = cx.update(|cx| SettingsHub::refresh_requests(cx));
    click(cx, handle, "cli-sign-in-default-Codex");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![codexbar_providers::cli_sign_in::Cli::Codex]
    );
    assert!(cx.update(|cx| SettingsHub::refresh_requests(cx)) > before);

    // Configured Claude Automatic row: offers CLI sign-in in Settings.
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-1", cx)
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, "cli-sign-in-cl-1");
    cx.run_until_parked();
    assert_eq!(
        *cli.runs.lock().unwrap(),
        vec![
            codexbar_providers::cli_sign_in::Cli::Codex,
            codexbar_providers::cli_sign_in::Cli::Claude,
        ]
    );

    // Failing GitHub CLI sign-in from Copilot CommandLine row shows actionable error notice in Settings.
    let failing = FakeCliSignIn::failing(codexbar_providers::cli_sign_in::CliSignInError::Failed);
    cx.update(|cx| crate::sign_in_help::init_with(cx, failing));
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-2", cx)
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, "cli-sign-in-cp-1");
    cx.run_until_parked();
    let notice = cx.update(|cx| SettingsHub::global(cx).notice()).unwrap_or_default();
    assert!(
        notice.contains("gh auth login"),
        "Settings notice explains what to run: {notice}"
    );
}

#[gpui_kit::test]
fn closing_dashboard_or_settings_while_cli_sign_in_runs_still_clears_running_state(cx: &mut TestAppContext) {
    use codexbar_providers::cli_sign_in::Cli;
    let settings = TempSettings::new(
        "close-window-cli-sign-in",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "cp-1", "providerId": "Copilot", "displayLabel": "Work", "enabled": true,
              "authenticationMethod": "CommandLine", "externalAccountId": "octocat" } ] }"#,
    );
    let cli = Arc::new(FakeCliSignIn::default());
    cx.update(|cx| crate::sign_in_help::init_with(cx, cli.clone()));
    let copilot = FakeProvider::for_account(Provider::Copilot, "cp-1", None).failing_with(ProviderError::NotSignedIn {
        hint: "Sign in to the GitHub CLI for this account.",
    });
    let dashboard = open_live(cx, &settings, vec![copilot]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let before = cx.update(|cx| SettingsHub::refresh_requests(cx));
    click_unparked(cx, handle, "cli-sign-in-Copilot-cp-1");
    assert!(cx.update(|cx| crate::sign_in_help::is_running(cx, Cli::GitHub)));
    // Close the dashboard window and drop its entity before the background CLI sign-in finishes.
    cx.update_window(handle, |_, window, _| window.remove_window()).unwrap();
    drop(dashboard);
    cx.run_until_parked();
    assert!(
        !cx.update(|cx| crate::sign_in_help::is_running(cx, Cli::GitHub)),
        "closing the dashboard while signing in must not leave RunningClis stuck"
    );
    assert!(
        cx.update(|cx| SettingsHub::refresh_requests(cx)) > before,
        "completing a sign-in after closing the dashboard still triggers a refresh"
    );
    assert!(
        cx.update(|cx| crate::sign_in_help::try_start(cx, Cli::GitHub)),
        "the CLI can be started again after cleanup"
    );
    cx.update(|cx| crate::sign_in_help::finish(cx, Cli::GitHub));

    // Same guarantee when closing Settings while a CLI sign-in started from Settings is in flight.
    let settings_handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    cx.update_window(settings_handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-0", cx)
    })
    .unwrap();
    cx.run_until_parked();
    click_unparked(cx, settings_handle, "cli-sign-in-default-Codex");
    assert!(cx.update(|cx| crate::sign_in_help::is_running(cx, Cli::Codex)));
    cx.update_window(settings_handle, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert!(
        !cx.update(|cx| crate::sign_in_help::is_running(cx, Cli::Codex)),
        "closing Settings while signing in must not leave RunningClis stuck"
    );
}

#[gpui_kit::test]
fn focused_failure_lookup_ignores_another_providers_matching_account_id(cx: &mut TestAppContext) {
    struct OutcomeFailure;
    impl UsageProvider for OutcomeFailure {
        fn name(&self) -> &'static str {
            "Claude"
        }
        fn fetch(&self, _now: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
            Ok(Vec::new())
        }
        fn fetch_outcomes(
            &self,
            _now: chrono::DateTime<chrono::Utc>,
        ) -> Result<Vec<codexbar_providers::AccountOutcome>, ProviderError> {
            Ok(vec![codexbar_providers::AccountOutcome::Failed {
                account: AccountId::new("shared-id"),
                label: None,
                error: ProviderError::NotSignedIn {
                    hint: "Sign in to Claude Code with your Claude account.",
                },
            }])
        }
    }

    let settings = TempSettings::new("focused-failure-provider-scope", "{}");
    let codex = FakeProvider::for_account(Provider::Codex, "shared-id", None).failing_with(ProviderError::Expired {
        hint: "Sign in to the Codex CLI again.",
    });
    codex.set(Some(0.4));
    let _dashboard = open_live_fixed(cx, &settings, vec![Arc::new(OutcomeFailure), codex.clone()]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // Claude failed with outcome id "shared-id", while Codex succeeded with the same id.
    assert!(visible(cx, handle, "failure-Claude"));
    assert!(
        !visible(cx, handle, "focused-failure-Claude")
            && !visible(cx, handle, "focused-failure-ChatGPT · Codex-shared-id"),
        "a healthy Codex account must not inherit Claude's failure with the same account id"
    );

    // When Codex also becomes stale, the focused Codex panel must show Codex's failure, not Claude's earlier entry.
    codex.set(None);
    cx.update(SettingsHub::request_refresh);
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert!(
        !visible(cx, handle, "focused-failure-Claude"),
        "focused Codex panel must not match Claude's failure"
    );
    assert!(
        visible(cx, handle, "focused-failure-ChatGPT · Codex-shared-id"),
        "focused Codex panel shows Codex's own failure"
    );
}

#[gpui_kit::test]
fn one_antigravity_connection_runs_at_a_time(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-singleton", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    let handle = open_gemini_accounts(cx, &settings, &fake);
    let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
    cx.update(|cx| cx.set_global(crate::gemini_sign_in::Running(active.clone())));
    click(cx, handle, "sign-in-gm-1");
    assert_eq!(fake.0.checks.load(Ordering::SeqCst), 0);
    assert!(!exists(cx, handle, "gemini-sign-in-status"));
    active.store(false, Ordering::SeqCst);
    click(cx, handle, "sign-in-gm-1");
    assert_eq!(fake.0.checks.load(Ordering::SeqCst), 1);
}

#[gpui_kit::test]
fn a_usage_check_completing_after_cancel_cannot_enable_antigravity(cx: &mut TestAppContext) {
    use gpui_kit::component::WindowExt as _;
    let settings = TempSettings::new("antigravity-late-cancel", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    *fake.0.outcome.lock().unwrap() = Some(Ok(()));
    let handle = open_gemini_accounts(cx, &settings, &fake);
    cx.update_window(handle, |_, window, cx| {
        window.click("sign-in-gm-1", cx);
        window.close_dialog(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!saved_settings(&settings).accounts()[0].gemini_coding);
    assert!(gemini_session(cx, "gm-1:gemini-apps").is_none());
}

#[gpui_kit::test]
fn an_account_removed_during_the_usage_check_is_not_recreated(cx: &mut TestAppContext) {
    let settings = TempSettings::new("antigravity-removed", GEMINI_ACCOUNT);
    let fake = FakeGemini::default();
    *fake.0.outcome.lock().unwrap() = Some(Ok(()));
    let handle = open_gemini_accounts(cx, &settings, &fake);
    cx.update_window(handle, |_, window, cx| {
        window.click("sign-in-gm-1", cx);
        SettingsHub::update(cx, |settings| {
            settings.remove("gm-1");
            Ok(())
        })
        .unwrap();
    })
    .unwrap();
    cx.run_until_parked();
    assert!(saved_settings(&settings).accounts().is_empty());
    assert!(label_of(cx, "gemini-sign-in-error").unwrap().contains("removed"));
}

#[gpui_kit::test]
fn connecting_antigravity_cannot_duplicate_another_accounts_shared_feed(cx: &mut TestAppContext) {
    let mut data: serde_json::Value = serde_json::from_str(GEMINI_ACCOUNT).unwrap();
    data["accounts"].as_array_mut().unwrap().push(serde_json::json!({"id":"other","providerId":"Gemini","displayLabel":"Other", "enabled":true, "authenticationMethod":"Automatic", "geminiCodingFromCli":true}));
    let settings = TempSettings::new("antigravity-feed-owner", &data.to_string());
    let fake = FakeGemini::default();
    *fake.0.outcome.lock().unwrap() = Some(Ok(()));
    let handle = open_gemini_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gm-1");
    assert!(
        !saved_settings(&settings)
            .accounts()
            .iter()
            .find(|a| a.id == "gm-1")
            .unwrap()
            .gemini_coding
    );
    assert!(
        label_of(cx, "gemini-sign-in-error")
            .unwrap()
            .contains("already shows Antigravity")
    );
}

#[gpui_kit::test]
fn editing_a_gemini_account_does_not_force_the_retired_cookie_method(cx: &mut TestAppContext) {
    let settings = TempSettings::new("gemini-method", &GEMINI_ACCOUNT.replace("BrowserSession", "Automatic"));
    let handle = open_gemini_accounts(cx, &settings, &FakeGemini::default());
    click(cx, handle, "edit-gm-1");
    click(cx, handle, "account-save");
    assert_eq!(
        saved_settings(&settings).accounts()[0].method,
        codexbar_store::settings::AuthMethod::Automatic
    );
}

#[gpui_kit::test]
fn gemini_stays_off_until_an_account_is_added(cx: &mut TestAppContext) {
    let settings = TempSettings::new("gemini-off", "{}");
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    assert!(adapters.iter().all(|a| a.name() != "Gemini"));
}

#[gpui_kit::test]
fn one_gemini_account_shows_the_antigravity_clis_coding_quotas(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "gemini-coding-once",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gm-1", "providerId": "Gemini", "displayLabel": "Personal", "enabled": true,
              "authenticationMethod": "BrowserSession", "geminiCodingFromCli": true } ] }"#,
    );
    let handle = open_gemini_accounts(cx, &settings, &FakeGemini::default());
    assert!(saved_settings(&settings).accounts()[0].gemini_coding);
    click(cx, handle, "add-Gemini");
    // Name, method, then coding quotas: from Off, the second Down reaches the CLI.
    press(cx, handle, "tab");
    press(cx, handle, "tab");
    press(cx, handle, "down");
    press(cx, handle, "down");
    press(cx, handle, "enter");
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("“Personal” already shows the Antigravity CLI's coding quotas. It has one sign-in.")
    );
    assert_eq!(saved_settings(&settings).accounts().len(), 1);
}

// Grok (#108): the Grok CLI's own sign-in in a home per account, faked so tests never start the CLI or reach xAI.

mod grok_fixture {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use crate::grok_sign_in::SignInService;

    #[derive(Default)]
    pub struct State {
        /// The subject a sign-in writes and userinfo confirms; `None` fails the sign-in.
        pub signs_in_as: Mutex<Option<String>>,
    }

    #[derive(Default, Clone)]
    pub struct FakeGrok(pub Arc<State>);

    impl SignInService for FakeGrok {
        fn sign_in(&self, home: &Path, _: &AtomicBool) -> Result<(), String> {
            let Some(subject) = self.0.signs_in_as.lock().unwrap().clone() else {
                return Err("The Grok CLI window was closed before signing in.".into());
            };
            std::fs::create_dir_all(home).unwrap();
            let auth = format!(
                r#"{{"https://auth.x.ai::client":{{"key":"tok-{subject}","expires_at":"2099-01-01T00:00:00Z",
                "user_id":"{subject}","email":"{subject}@example.com"}}}}"#
            );
            std::fs::write(home.join("auth.json"), auth).unwrap();
            Ok(())
        }

        fn subject(&self, token: &str) -> Result<String, String> {
            Ok(token.trim_start_matches("tok-").to_owned())
        }
    }
}

use grok_fixture::FakeGrok;

fn open_grok_accounts(cx: &mut TestAppContext, settings: &TempSettings, fake: &FakeGrok) -> AnyWindowHandle {
    let fake = fake.clone();
    cx.update(|cx| crate::grok_sign_in::init_with(cx, Arc::new(fake)));
    let handle = open_settings_page(cx, settings, MemoryCredentialStore::default(), 1);
    // Grok is the twelfth group; Settings renders only groups in view, so scroll it in.
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-11", cx)
    })
    .unwrap();
    cx.run_until_parked();
    handle
}

const GROK_ACCOUNT: &str = r#"{ "accountConfigurationVersion": 1, "accounts": [
    { "id": "gk-1", "providerId": "Grok", "displayLabel": "Me", "enabled": true, "authenticationMethod": "OAuth" } ] }"#;

#[gpui_kit::test]
fn a_grok_account_signs_in_through_the_cli_in_its_own_home(cx: &mut TestAppContext) {
    let settings = TempSettings::new("grok-sign-in", GROK_ACCOUNT);
    let fake = FakeGrok::default();
    *fake.0.signs_in_as.lock().unwrap() = Some("sub-1".into());
    let handle = open_grok_accounts(cx, &settings, &fake);
    assert_eq!(
        label_of(cx, "account-detail-gk-1").as_deref(),
        Some("OAuth · Not signed in")
    );
    click(cx, handle, "sign-in-gk-1");
    assert!(
        !exists(cx, handle, "grok-sign-in-status"),
        "the dialog closes once signed in"
    );
    let record = saved_settings(&settings).accounts()[0].clone();
    assert_eq!(record.external_id.as_deref(), Some("sub-1"));
    let home = settings.0.join("grok").join(crate::codex_sign_in::folder_name("gk-1"));
    assert!(
        home.join("auth.json").is_file(),
        "the sign-in lives in the account's own Grok home"
    );
    assert!(
        std::fs::read_dir(settings.0.join("grok")).unwrap().count() == 1,
        "the temporary home is gone"
    );
    assert_eq!(
        label_of(cx, "account-detail-gk-1").as_deref(),
        Some("OAuth · sub-1@example.com")
    );
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let grok: Vec<_> = adapters.iter().filter(|a| a.name() == "Grok").collect();
    assert_eq!(grok.len(), 1);
    assert_eq!(grok[0].account_id(), Some("gk-1"));

    click(cx, handle, "sign-out-gk-1");
    assert!(!home.exists(), "signing out deletes the account's Grok home");
    assert_eq!(
        saved_settings(&settings).accounts()[0].external_id.as_deref(),
        Some("sub-1")
    );
}

#[gpui_kit::test]
fn a_grok_sign_in_that_cant_be_saved_keeps_the_earlier_home(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "grok-resign-fails",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gk-1", "providerId": "Grok", "displayLabel": "Me", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "sub-1" } ] }"#,
    );
    let home = settings.0.join("grok").join(crate::codex_sign_in::folder_name("gk-1"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("auth.json"), "earlier").unwrap();
    let fake = FakeGrok::default();
    *fake.0.signs_in_as.lock().unwrap() = Some("sub-1".into());
    let handle = open_grok_accounts(cx, &settings, &fake);
    let unsavable = Unsavable::new(&settings);
    click(cx, handle, "sign-in-gk-1");
    drop(unsavable);
    assert!(
        label_of(cx, "grok-sign-in-error").is_some_and(|e| e.starts_with("The sign-in couldn't be saved")),
        "the save failed"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("auth.json")).unwrap(),
        "earlier",
        "the account keeps its earlier sign-in"
    );
    assert_eq!(
        std::fs::read_dir(settings.0.join("grok")).unwrap().count(),
        1,
        "no backup or temporary home is left"
    );
}

#[gpui_kit::test]
fn an_interrupted_grok_sign_in_gets_its_earlier_home_back_at_start(cx: &mut TestAppContext) {
    let settings = TempSettings::new("grok-interrupted", GROK_ACCOUNT);
    let grok = settings.0.join("grok");
    let name = crate::codex_sign_in::folder_name("gk-1");
    std::fs::create_dir_all(grok.join(format!("{name}.previous"))).unwrap();
    std::fs::write(grok.join(format!("{name}.previous")).join("auth.json"), "earlier").unwrap();
    std::fs::create_dir_all(grok.join("other.previous")).unwrap();
    std::fs::create_dir_all(grok.join("other")).unwrap();
    let _handle = open_grok_accounts(cx, &settings, &FakeGrok::default());
    cx.update(crate::grok_sign_in::clean_up);
    assert_eq!(
        std::fs::read_to_string(grok.join(&name).join("auth.json")).unwrap(),
        "earlier",
        "the home that was set aside is back"
    );
    assert!(
        !grok.join("other.previous").exists(),
        "a backup whose home arrived is deleted"
    );
}

#[gpui_kit::test]
fn signing_a_grok_account_in_as_someone_else_keeps_nothing(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "grok-rebind",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gk-1", "providerId": "Grok", "displayLabel": "Me", "enabled": true,
              "authenticationMethod": "OAuth", "externalAccountId": "sub-1" } ] }"#,
    );
    let fake = FakeGrok::default();
    *fake.0.signs_in_as.lock().unwrap() = Some("sub-9".into());
    let handle = open_grok_accounts(cx, &settings, &fake);
    click(cx, handle, "sign-in-gk-1");
    assert_eq!(
        label_of(cx, "grok-sign-in-error").as_deref(),
        Some("This account was signed in to a different xAI account. Add another Grok account for it.")
    );
    let home = settings.0.join("grok").join(crate::codex_sign_in::folder_name("gk-1"));
    assert!(!home.exists(), "nothing is kept for the other account");
    assert!(
        std::fs::read_dir(settings.0.join("grok"))
            .map(|e| e.count())
            .unwrap_or(0)
            == 0,
        "the temporary home is gone"
    );
}

#[gpui_kit::test]
fn a_grok_sign_in_that_doesnt_finish_says_so(cx: &mut TestAppContext) {
    let settings = TempSettings::new("grok-fails", GROK_ACCOUNT);
    let handle = open_grok_accounts(cx, &settings, &FakeGrok::default());
    click(cx, handle, "sign-in-gk-1");
    assert_eq!(
        label_of(cx, "grok-sign-in-error").as_deref(),
        Some("The Grok CLI window was closed before signing in.")
    );
    assert_eq!(saved_settings(&settings).accounts()[0].external_id, None);
}

#[gpui_kit::test]
fn grok_stays_off_until_an_account_is_added(cx: &mut TestAppContext) {
    let settings = TempSettings::new("grok-off", "{}");
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    assert!(adapters.iter().all(|a| a.name() != "Grok"));
}

#[gpui_kit::test]
fn each_greptile_account_uses_its_own_saved_key_over_the_environment(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "greptile-saved-first",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "gr-1", "providerId": "Greptile", "displayLabel": "Acme", "enabled": true,
              "authenticationMethod": "ApiKey" },
            { "id": "gr-2", "providerId": "Greptile", "displayLabel": "Side", "enabled": true,
              "authenticationMethod": "ApiKey" } ] }"#,
    );
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    cx.update(|cx| {
        let store = SettingsHub::global(cx).credentials();
        store.write("gr-1", "key-for-acme").unwrap();
        store.write("gr-2", "key-for-side").unwrap();
    });
    let resolved = cx.update(|cx| {
        let hub = SettingsHub::global(cx);
        hub.settings()
            .accounts()
            .iter()
            .map(|record| hub.secret_for(record))
            .collect::<Vec<_>>()
    });
    // Whatever GREPTILE_API_KEY holds on this machine, each organization keeps its own key.
    assert!(
        resolved[0].0.as_deref() == Some("key-for-acme") && resolved[1].0.as_deref() == Some("key-for-side"),
        "each account's saved key wins"
    );
    assert!(matches!(
        resolved[0].1,
        codexbar_store::credentials::SecretSource::CredentialManager
    ));
}

#[gpui_kit::test]
fn an_x_subscription_account_saves_only_with_automatic(cx: &mut TestAppContext) {
    let settings = TempSettings::new("x-subscription-automatic", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    let entry = crate::catalog::PROVIDERS
        .iter()
        .position(|info| info.id == codexbar_store::settings::names::X_SUBSCRIPTION)
        .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click(format!("0-1-{entry}"), cx)
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, "add-XSubscription");
    // OAuth: the open list starts on Automatic, so the first Down stays there.
    press(cx, handle, "tab");
    for _ in 0..4 {
        press(cx, handle, "down");
    }
    press(cx, handle, "enter");
    click(cx, handle, "account-save");
    assert_eq!(
        label_of(cx, "account-error").as_deref(),
        Some("An X Subscription account uses the Grok CLI's and the Cursor app's own sign-ins: choose Automatic.")
    );
    assert!(saved_settings(&settings).accounts().is_empty());
}

#[gpui_kit::test]
fn one_automatic_x_subscription_account_runs_and_owns_its_history(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "x-subscription-owned",
        r#"{ "accountConfigurationVersion": 1, "accounts": [
            { "id": "xs-1", "providerId": "XSubscription", "displayLabel": "Me", "enabled": true,
              "authenticationMethod": "Automatic" },
            { "id": "xs-2", "providerId": "XSubscription", "displayLabel": "Again", "enabled": true,
              "authenticationMethod": "Automatic" },
            { "id": "xs-3", "providerId": "XSubscription", "displayLabel": "OAuth", "enabled": true,
              "authenticationMethod": "OAuth" } ] }"#,
    );
    let _handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    let adapters = cx.update(|cx| crate::providers::enabled(SettingsHub::global(cx)));
    let x: Vec<_> = adapters.iter().filter(|a| a.name() == "X Subscription").collect();
    assert_eq!(x.len(), 1, "the machine-wide sign-ins are read once");
    assert_eq!(x[0].account_id(), Some("xs-1"));
    let owned = cx.update(|cx| crate::providers::owned_account_ids(SettingsHub::global(cx)));
    assert_eq!(owned.get("xs-1").map(String::as_str), Some("xs-1"));
}

// The Spend view (#215).

/// Every row label in a Spend list, in order: `spend-row-0`, `spend-row-1`, … until one is missing.
fn spend_rows(cx: &mut TestAppContext, prefix: &str) -> Vec<String> {
    (0..)
        .map_while(|ix| label_of(cx, gpui_kit::ElementId::Name(format!("{prefix}-{ix}").into())))
        .collect()
}

#[gpui_kit::test]
fn the_spend_view_totals_each_currency_and_counts_only_net_spend(cx: &mut TestAppContext) {
    let settings = TempSettings::new("spend-demo", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    click(cx, handle, ("view-tab", 1usize));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    // Cursor's $12.40 on-demand plus GitHub's $23.89 net; Claude's euros stay apart.
    assert_eq!(
        label(cx, handle, "spend-total-USD").as_deref(),
        Some("Spent this period · USD: $36.29, 2 accounts")
    );
    assert_eq!(
        label(cx, handle, "spend-total-EUR").as_deref(),
        Some("Spent this period · EUR: €4.20, 1 account")
    );
    assert_eq!(
        label(cx, handle, "balance-total-USD").as_deref(),
        Some("Prepaid left: $43.87, 5 accounts")
    );
    let first = label(cx, handle, "spend-runs-out-first").unwrap();
    assert!(first.starts_with("Runs out first: OpenRouter, "), "{first}");

    let spend = spend_rows(cx, "spend-row");
    assert_eq!(spend.len(), 3, "{spend:?}");
    let github = spend.iter().find(|row| row.starts_with("GitHub Billing")).unwrap();
    assert!(
        github.starts_with("GitHub Billing · HemSoft, Net spend: $23.89, No limit, Resets in "),
        "{github}"
    );
    assert!(
        github.ends_with("Gross charges $605.52 · Discounts $581.63"),
        "{github}"
    );
    let cursor = spend.iter().find(|row| row.starts_with("Cursor")).unwrap();
    assert!(
        cursor.starts_with("Cursor, On-demand: $12.40 of $50.00, 25% used, ") && cursor.contains("% at reset"),
        "{cursor}"
    );
    let claude = spend.iter().find(|row| row.starts_with("Claude")).unwrap();
    assert_eq!(
        claude,
        "Claude · personal · Max 20x, Extra usage: €4.20 of €20.00, 21% used, No reset date"
    );

    let balances = spend_rows(cx, "balance-row");
    assert_eq!(balances.len(), 5, "{balances:?}");
    assert!(
        balances
            .iter()
            .any(|row| row.starts_with("OpenRouter, Credits: $18.42 left, About 6 days left, until ")),
        "{balances:?}"
    );
    assert!(
        balances.contains(&"X Subscription · Personal, Extra usage credits: $0.00 left, Empty".to_owned()),
        "{balances:?}"
    );
    assert!(
        balances.contains(&"Moonshot (Kimi), Balance: $7.85 left, No spending rate known yet".to_owned()),
        "{balances:?}"
    );

    let chart = label(cx, handle, "spend-chart-region").unwrap();
    assert!(chart.starts_with("Spend over 30 days. Latest $36.29, up "), "{chart}");
    assert!(label(cx, handle, "spend-empty").is_none());
}

#[gpui_kit::test]
fn the_spend_view_reads_by_keyboard(cx: &mut TestAppContext) {
    let settings = TempSettings::new("spend-keys", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    click(cx, handle, ("view-tab", 1usize));
    let focused = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle, |_, window, _| {
            window.try_find(id).and_then(|found| found.focused())
        })
        .unwrap()
    };
    // Tab reaches the first spend row, then each row in turn.
    let mut presses = 0;
    while focused(cx, "spend-row-0") != Some(true) {
        press(cx, handle, "tab");
        presses += 1;
        assert!(presses < 40, "Tab never reached the first spend row");
    }
    press(cx, handle, "tab");
    assert_eq!(focused(cx, "spend-row-1"), Some(true));

    // The chart is a stop of its own, and the arrows read it a day at a time.
    while focused(cx, "spend-chart-region") != Some(true) {
        press(cx, handle, "tab");
        presses += 1;
        assert!(presses < 60, "Tab never reached the spend chart");
    }
    let latest = label(cx, handle, "spend-readout").unwrap();
    assert!(latest.ends_with(" · $36.29"), "{latest}");
    press(cx, handle, "home");
    let oldest = label(cx, handle, "spend-readout").unwrap();
    assert_ne!(oldest, latest);
    press(cx, handle, "end");
    assert_eq!(label(cx, handle, "spend-readout"), Some(latest));
}

#[gpui_kit::test]
fn the_spend_view_points_to_accounts_when_nothing_reports_money(cx: &mut TestAppContext) {
    let settings = TempSettings::new("spend-empty", "{}");
    let dashboard = open_live(
        cx,
        &settings,
        vec![FakeProvider::new(Provider::Codex, "codex", Some(0.5))],
    );
    cx.run_until_parked();
    let handle = cx.windows()[0];
    click(cx, handle, ("view-tab", 1usize));
    let empty = label_of(cx, "spend-empty").unwrap();
    assert_eq!(empty, "No account reports spend or a prepaid balance");
    assert!(label_of(cx, "spend-row-0").is_none());
    click(cx, handle, "spend-open-accounts");
    assert_eq!(cx.update(|cx| dashboard.read(cx).view()), DashboardView::Settings);
}

/// One OpenRouter balance on the first fetch, then a network failure on every later one.
struct BalanceThenFailing {
    calls: AtomicUsize,
}

impl UsageProvider for BalanceThenFailing {
    fn name(&self) -> &'static str {
        Provider::OpenRouter.display_name()
    }

    fn fetch(&self, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
            return Err(ProviderError::Network);
        }
        Ok(vec![AccountSnapshot::new(
            AccountId::new("openrouter"),
            Provider::OpenRouter,
            vec![Metric::Balance {
                label: "Credits".into(),
                remaining: codexbar_core::Money::from_cents(1842),
                burn_per_day: Some(codexbar_core::Money::from_cents(310)),
            }],
            now,
        )])
    }
}

#[gpui_kit::test]
fn the_spend_view_labels_amounts_a_failed_refresh_left_behind(cx: &mut TestAppContext) {
    let settings = TempSettings::new("spend-stale", "{}");
    let provider: Arc<dyn UsageProvider> = Arc::new(BalanceThenFailing {
        calls: AtomicUsize::new(0),
    });
    let dashboard = open_live_fixed(cx, &settings, vec![provider]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    click(cx, handle, ("view-tab", 1usize));
    let fresh = label_of(cx, "balance-row-0").unwrap();
    assert_eq!(fresh.matches("Stale").count(), 0, "{fresh}");
    assert!(label_of(cx, "spend-stale-note").is_none());

    refresh(cx, &dashboard);
    let stale = label_of(cx, "balance-row-0").unwrap();
    assert!(
        stale.starts_with("OpenRouter, Credits: $18.42 left, Stale, from "),
        "{stale}"
    );
    assert_eq!(
        label_of(cx, "spend-stale-note").as_deref(),
        Some("1 account wasn't refreshed: its amounts are the last known, and the totals include them.")
    );
}

#[gpui_kit::test]
fn the_spend_view_says_a_money_account_failed_instead_of_claiming_none(cx: &mut TestAppContext) {
    let settings = TempSettings::new("spend-unavailable", "{}");
    let cursor = FakeProvider::new(Provider::Cursor, "cursor", None);
    let dashboard = open_live(cx, &settings, vec![cursor]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    click(cx, handle, ("view-tab", 1usize));
    assert!(
        label_of(cx, "spend-empty").is_none(),
        "a configured money account is not 'no account'"
    );
    assert_eq!(
        label_of(cx, "spend-pending").as_deref(),
        Some("Couldn't fetch spend yet. Couldn't fetch Cursor; see Usage for the error and a retry.")
    );
    click(cx, handle, "spend-open-usage");
    assert_eq!(cx.update(|cx| dashboard.read(cx).view()), DashboardView::Usage);
}

// Focus-card choices (#218).

/// Scrolls the dashboard to its end, where the focus cards are.
fn scroll_to_cards(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.scroll("main-scroll", ScrollDelta::Pixels(point(px(0.), px(-6000.))), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// True when an element with `id` was drawn.
fn drawn(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .unwrap()
}

/// Opens card `card`'s menu and picks item `item` (0 is Automatic).
fn pick_card_menu(cx: &mut TestAppContext, handle: AnyWindowHandle, card: usize, item: usize) {
    scroll_to_cards(cx, handle);
    click(cx, handle, ("focus-card-menu", card));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.within("popup-menu").click(item, cx)
    })
    .unwrap();
    cx.run_until_parked();
}

/// Opens card `card`'s menu and picks the entry labelled `label`.
fn pick_card_menu_entry(cx: &mut TestAppContext, handle: AnyWindowHandle, card: usize, label: &str) {
    scroll_to_cards(cx, handle);
    click(cx, handle, ("focus-card-menu", card));
    let item = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            (0..64usize).find(|ix| {
                window
                    .within("popup-menu")
                    .try_find(*ix)
                    .is_some_and(|found| found.label() == Some(label))
            })
        })
        .unwrap()
        .unwrap_or_else(|| panic!("no menu entry {label:?} on card {card}"));
    cx.update_window(handle, |_, window, cx| window.within("popup-menu").click(item, cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn each_card_shows_the_limit_and_view_chosen_from_its_menu(cx: &mut TestAppContext) {
    // Claude: Weekly as a graph, Weekly as a gauge, and the 5-hour window as a bar (#230).
    let settings = TempSettings::new("focus-limits", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let request = crate::handoff::FocusRequest {
        account: "claude-personal".into(),
        metric: None,
    };
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&request, cx)));
    cx.run_until_parked();
    // Automatic: Claude's primary limit, the 5-hour window as the provider lists it first (#246), has a window curve.
    assert!(exists(cx, handle, "focus-window-card"));
    assert!(!exists(cx, handle, "focus-trend-card"));

    pick_card_menu_entry(cx, handle, 0, "Weekly as a graph");
    // Weekly's own trend: it has no window curve.
    assert!(exists(cx, handle, "focus-trend-card"));
    assert!(!exists(cx, handle, "focus-window-card"));

    pick_card_menu_entry(cx, handle, 1, "Weekly");
    let ring = label_of(cx, "focus-share").unwrap();
    assert!(ring.starts_with("Weekly: 82% used"), "{ring}");

    pick_card_menu_entry(cx, handle, 2, "5-hour window as a bar");
    let bar = label_of(cx, "focus-bar-2").unwrap();
    assert!(bar.starts_with("5-hour window: 64% used"), "{bar}");

    // Saved per account and per card.
    let saved = std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        json["focusCards"]["claude-personal"]["limits"],
        serde_json::json!([
            {"key": "weekly", "view": "graph"},
            null,
            {"key": "5-hour-window", "view": "bar"}
        ])
    );
    assert_eq!(
        json["focusCards"]["claude-personal"]["rings"],
        serde_json::json!(["weekly"])
    );

    // Back to the card's own view: picking it clears the card's limit.
    pick_card_menu_entry(cx, handle, 2, "Usage by day");
    assert!(label_of(cx, "focus-bar-2").is_none());
    let saved = std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        json["focusCards"]["claude-personal"]["limits"],
        serde_json::json!([{"key": "weekly", "view": "graph"}, null, null])
    );
}

#[gpui_kit::test]
fn a_gauge_on_another_card_has_its_own_ids_and_no_second_size_slider(cx: &mut TestAppContext) {
    let settings = TempSettings::new("focus-limit-gauge", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let request = crate::handoff::FocusRequest {
        account: "claude-personal".into(),
        metric: None,
    };
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&request, cx)));
    cx.run_until_parked();
    pick_card_menu_entry(cx, handle, 0, "5-hour window as a gauge");
    let first = label_of(cx, "focus-share-0").unwrap();
    assert!(first.starts_with("5-hour window: 64% used"), "{first}");
    // The gauge card keeps its own ring, and the one size slider stays on it (#219, #230).
    assert!(label_of(cx, "focus-share").is_some());
    let sliders = cx
        .update_window(handle, |_, window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .filter(|node| node.role() == Some(gpui_kit::Role::Slider))
                .count()
        })
        .unwrap();
    assert_eq!(sliders, 1);
}

#[gpui_kit::test]
fn the_gauge_card_shows_the_limits_chosen_from_its_menu(cx: &mut TestAppContext) {
    let settings = TempSettings::new("focus-rings", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let request = crate::handoff::FocusRequest {
        account: "claude-personal".into(),
        metric: None,
    };
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&request, cx)));
    cx.run_until_parked();
    assert!(
        label_of(cx, "focus-card-limits").is_none(),
        "one ring until more are chosen"
    );

    // Claude's limits are the 5-hour window, Weekly and Extra usage, after Automatic, in the provider's order (#246).
    pick_card_menu(cx, handle, 1, 1);
    pick_card_menu(cx, handle, 1, 2);
    let first = label_of(cx, ("focus-ring", 0usize)).unwrap();
    let second = label_of(cx, ("focus-ring", 1usize)).unwrap();
    assert!(first.starts_with("5-hour window: 64% used"), "{first}");
    assert!(second.starts_with("Weekly: 82% used"), "{second}");
    assert!(label_of(cx, ("focus-ring", 2usize)).is_none());

    // The ring size slider overlays the card's edge rather than taking a column from the rings (#219): the last
    // ring reaches the card's content edge, 1rem in from its border, and the slider stays inside the card.
    let (ring, card, slider) = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            (
                window.find(("focus-ring", 1usize)).bounds(),
                window.find("focus-card-limits").bounds(),
                window.find("ring-size").bounds(),
            )
        })
        .unwrap();
    let content_right = card.origin.x + card.size.width - gpui_kit::px(17.);
    assert!(
        ring.origin.x + ring.size.width >= content_right,
        "ring {ring:?} spans card {card:?}"
    );
    assert!(
        slider.origin.x + slider.size.width <= card.origin.x + card.size.width,
        "slider {slider:?} inside card {card:?}"
    );

    // Saved per account, in dashboard.json.
    let saved = std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        json["focusCards"]["claude-personal"]["rings"],
        serde_json::json!(["5-hour-window", "weekly"])
    );

    // Automatic again: one ring, and the account leaves the file's choices.
    pick_card_menu(cx, handle, 1, 0);
    assert!(label_of(cx, ("focus-ring", 0usize)).is_none());
    let saved = std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert!(json["focusCards"].get("claude-personal").is_none(), "{json}");
}

#[gpui_kit::test]
fn the_usage_and_activity_cards_switch_from_their_menus(cx: &mut TestAppContext) {
    let settings = TempSettings::new("focus-views", "{}");
    let (handle, _dashboard) = open_dashboard(cx, &settings);
    // The first account, Codex personal, has a window curve and requests by hour.
    assert!(drawn(cx, handle, "focus-window-plot"));
    assert!(!drawn(cx, handle, "focus-days-plot"), "requests by hour by default");
    // Usage card: Automatic, This window and the last, Last 14 days.
    pick_card_menu(cx, handle, 0, 2);
    assert!(
        !drawn(cx, handle, "focus-window-plot"),
        "the trend replaces the window curve"
    );
    // Activity card: Automatic, Requests by hour, Usage by day.
    pick_card_menu(cx, handle, 2, 2);
    let days = label_of(cx, "focus-days-plot").unwrap();
    assert!(days.starts_with("Usage by day: "), "{days}");
}

// The gauge ring's size (#219).

#[gpui_kit::test]
fn the_ring_size_slider_moves_by_keyboard_saves_and_resets_from_the_menu(cx: &mut TestAppContext) {
    let settings = TempSettings::new("ring-size", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    scroll_to_cards(cx, handle);
    assert_eq!(value_of(cx, "ring-size").as_deref(), Some("20%"), "the old 120px ring");
    // The focus stop is the slider a screen reader meets, named and with its value (#222).
    let (role, label) = cx
        .update_window(handle, |_, window, _| {
            let found = window.find("ring-size");
            (found.role(), found.label().map(str::to_owned))
        })
        .unwrap();
    assert_eq!(role, Some(gpui_kit::Role::Slider));
    assert_eq!(label.as_deref(), Some("Ring size"));
    // The focus stop is the only slider node in the window, shown or not: gpui-kit's slider root, which would add a
    // second one, isn't drawn (#224, #228).
    let sliders: Vec<Option<String>> = cx
        .update_window(handle, |_, window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .filter(|node| node.role() == Some(gpui_kit::Role::Slider))
                .map(|node| node.label().map(str::to_owned))
                .collect()
        })
        .unwrap();
    assert_eq!(sliders, [Some("Ring size".to_owned())], "one named slider on screen");

    let focus = cx.update(|cx| dashboard.read(cx).ring_focus());
    cx.update_window(handle, |_, window, cx| focus.focus(window, cx))
        .unwrap();
    cx.run_until_parked();
    press(cx, handle, "up");
    assert_eq!(value_of(cx, "ring-size").as_deref(), Some("25%"));
    press(cx, handle, "home");
    assert_eq!(value_of(cx, "ring-size").as_deref(), Some("0%"));
    press(cx, handle, "end");
    assert_eq!(value_of(cx, "ring-size").as_deref(), Some("100%"));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap()).unwrap();
    assert_eq!(saved["ringSize"], serde_json::json!(100.0));

    // At its largest the ring still fills only its card: Codex personal's gauge card is its weekly window.
    let (ring, card) = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            (
                window.find("focus-share").bounds(),
                window.find("focus-card-weekly-window").bounds(),
            )
        })
        .unwrap();
    assert!(
        ring.origin.x >= card.origin.x
            && ring.origin.y >= card.origin.y
            && ring.origin.x + ring.size.width <= card.origin.x + card.size.width
            && ring.origin.y + ring.size.height <= card.origin.y + card.size.height,
        "ring {ring:?} inside card {card:?}"
    );

    // The pointer moves it through gpui-kit's own track, and letting go saves it: a click in the middle of the
    // track lands on 50% (#228).
    click(cx, handle, "ring-size");
    assert_eq!(value_of(cx, "ring-size").as_deref(), Some("50%"));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap()).unwrap();
    assert_eq!(saved["ringSize"], serde_json::json!(50.0));

    // The gauge card's menu: Automatic, 5-hour window, Weekly, then Default ring size once it was resized.
    pick_card_menu(cx, handle, 1, 3);
    assert_eq!(value_of(cx, "ring-size").as_deref(), Some("20%"));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap()).unwrap();
    assert!(saved.get("ringSize").is_none(), "{saved}");
}

#[gpui_kit::test]
fn the_ring_size_stays_put_while_preferences_are_read_only(cx: &mut TestAppContext) {
    // A newer dashboard.json can't be saved, so the size must not change only to revert after a restart (#222).
    let settings = TempSettings::new("ring-size-readonly", "{}");
    let newer = r#"{ "version": 2, "ringSize": 60 }"#;
    std::fs::write(settings.0.join("dashboard.json"), newer).unwrap();
    let (handle, dashboard) = open_dashboard(cx, &settings);
    scroll_to_cards(cx, handle);
    let focus = cx.update(|cx| dashboard.read(cx).ring_focus());
    cx.update_window(handle, |_, window, cx| focus.focus(window, cx))
        .unwrap();
    cx.run_until_parked();
    let before = value_of(cx, "ring-size");
    press(cx, handle, "up");
    press(cx, handle, "home");
    assert_eq!(value_of(cx, "ring-size"), before);
    assert_eq!(
        std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap(),
        newer
    );
}

// The usage table's columns resize by dragging their borders, and the widths are remembered (#245).
mod column_widths {
    use super::*;
    use gpui_kit::test::TestEventExt as _;
    use gpui_kit::{MouseButton, point};

    const ACCOUNT: usize = 0;
    const LIMIT: usize = 1;

    fn header_width(cx: &mut TestAppContext, handle: AnyWindowHandle, ix: usize) -> f32 {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            f32::from(window.find(("col-header", ix)).bounds().size.width)
        })
        .unwrap()
    }

    /// Drags the right border of column `ix` by `dx` pixels and lets go.
    fn drag_border(cx: &mut TestAppContext, handle: AnyWindowHandle, ix: usize, dx: f32) {
        cx.update_window(handle, |_, window, cx| {
            let header = window.find(("col-header", ix)).bounds();
            let start = point(header.right() - px(2.), header.center().y);
            window.pointer_down(start, MouseButton::Left, cx);
            window.pointer_move(start + point(px(dx / 2.), px(0.)), Some(MouseButton::Left), cx);
            window.pointer_move(start + point(px(dx), px(0.)), Some(MouseButton::Left), cx);
            window.pointer_up(start + point(px(dx), px(0.)), MouseButton::Left, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn saved_widths(settings: &TempSettings) -> serde_json::Value {
        let text = std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["columnWidths"].clone()
    }

    #[gpui_kit::test]
    fn a_dragged_column_keeps_its_width_after_a_restart(cx: &mut TestAppContext) {
        let settings = TempSettings::new("column-widths", "{}");
        let (handle, _) = open_dashboard(cx, &settings);
        let account = header_width(cx, handle, ACCOUNT);
        let limit = header_width(cx, handle, LIMIT);

        drag_border(cx, handle, ACCOUNT, 80.);
        let widened = header_width(cx, handle, ACCOUNT);
        assert!(widened > account + 60., "{account} widened to {widened}");
        drag_border(cx, handle, LIMIT, -40.);
        let narrowed = header_width(cx, handle, LIMIT);
        assert!(narrowed < limit - 25., "{limit} narrowed to {narrowed}");

        // Saved at once, unzoomed; a column never dragged isn't saved, so it keeps following its default.
        let saved = saved_widths(&settings);
        assert!(
            (saved["account"].as_f64().unwrap() as f32 - widened).abs() < 1.,
            "{saved}"
        );
        assert!(
            (saved["limit"].as_f64().unwrap() as f32 - narrowed).abs() < 1.,
            "{saved}"
        );
        assert_eq!(saved.as_object().unwrap().len(), 2, "only the dragged columns: {saved}");

        // A restart reads dashboard.json again and gives both columns their widths back.
        let (reopened, _) = open_dashboard(cx, &settings);
        assert!((header_width(cx, reopened, ACCOUNT) - widened).abs() < 1.);
        assert!((header_width(cx, reopened, LIMIT) - narrowed).abs() < 1.);
        assert!(
            (header_width(cx, reopened, 2) - header_width(cx, handle, 2)).abs() < 1.,
            "Used is untouched"
        );
    }

    #[gpui_kit::test]
    fn a_column_stops_at_its_minimum_and_saved_widths_follow_the_zoom(cx: &mut TestAppContext) {
        let settings = TempSettings::new("column-minimum", "{}");
        let (handle, _) = open_dashboard(cx, &settings);
        drag_border(cx, handle, ACCOUNT, -400.);
        assert!(
            (header_width(cx, handle, ACCOUNT) - 220.).abs() < 1.,
            "the account column's minimum"
        );
        assert_eq!(saved_widths(&settings)["account"], 220.0);

        cx.update(|cx| zoom::set_level(1.5, cx));
        cx.run_until_parked();
        assert!(
            (header_width(cx, handle, ACCOUNT) - 330.).abs() < 1.,
            "a saved width scales with the zoom like the defaults"
        );
        assert_eq!(saved_widths(&settings)["account"], 220.0, "and is still saved unzoomed");
    }

    fn has_header(cx: &mut TestAppContext, handle: AnyWindowHandle, ix: usize) -> bool {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find(("col-header", ix)).is_some()
        })
        .unwrap()
    }

    #[gpui_kit::test]
    fn a_column_dragged_back_to_its_default_forgets_its_saved_width(cx: &mut TestAppContext) {
        let settings = TempSettings::new("column-back-to-default", "{}");
        std::fs::write(
            settings.0.join("dashboard.json"),
            r#"{ "version": 1, "columnWidths": { "account": 320, "limit": 100 } }"#,
        )
        .unwrap();
        let (handle, dashboard) = open_dashboard(cx, &settings);
        assert!((header_width(cx, handle, ACCOUNT) - 320.).abs() < 1.);
        // The drag ends with the account column at its default of 275 and the limit column where it was.
        let table = cx.update(|cx| dashboard.read(cx).table().clone());
        cx.update(|cx| {
            table.update(cx, |table, cx| {
                let mut widths: Vec<_> = (0..8).filter_map(|ix| table.col_width(ix)).collect();
                widths[ACCOUNT] = px(275.);
                cx.emit(gpui_kit::component::table::TableEvent::ColumnWidthsChanged(widths));
            })
        });
        cx.run_until_parked();
        let saved = saved_widths(&settings);
        assert_eq!(
            saved.get("account"),
            None,
            "back at its default, so it follows the default again: {saved}"
        );
        assert_eq!(saved["limit"], 100, "an unmoved column keeps its saved width");
    }

    #[gpui_kit::test]
    fn columns_dont_resize_when_the_preferences_are_from_a_newer_version(cx: &mut TestAppContext) {
        let settings = TempSettings::new("column-read-only", "{}");
        let newer = r#"{ "version": 2, "columnWidths": { "account": 300 } }"#;
        std::fs::write(settings.0.join("dashboard.json"), newer).unwrap();
        let (handle, _) = open_dashboard(cx, &settings);
        let account = header_width(cx, handle, ACCOUNT);
        drag_border(cx, handle, ACCOUNT, 80.);
        assert!(
            (header_width(cx, handle, ACCOUNT) - account).abs() < 1.,
            "the border doesn't drag"
        );
        assert_eq!(
            std::fs::read_to_string(settings.0.join("dashboard.json")).unwrap(),
            newer
        );
    }

    #[gpui_kit::test]
    fn widths_hold_in_the_wide_layout_and_across_a_switch(cx: &mut TestAppContext) {
        const FIVE_HOUR_PERCENT: usize = 3;
        let settings = TempSettings::new("column-wide", "{}");
        let (handle, _) = open_dashboard_sized(cx, &settings, size(px(2600.), px(960.)));
        assert!(has_header(cx, handle, 15), "the wide table's sixteen columns");
        let five_hour = header_width(cx, handle, FIVE_HOUR_PERCENT);
        drag_border(cx, handle, FIVE_HOUR_PERCENT, 40.);
        drag_border(cx, handle, ACCOUNT, 60.);
        let widened_five_hour = header_width(cx, handle, FIVE_HOUR_PERCENT);
        let widened_account = header_width(cx, handle, ACCOUNT);
        assert!(
            widened_five_hour > five_hour + 30.,
            "{five_hour} widened to {widened_five_hour}"
        );
        let saved = saved_widths(&settings);
        assert!(
            (saved["5h-percent"].as_f64().unwrap() as f32 - widened_five_hour).abs() < 1.,
            "{saved}"
        );

        // Narrower than the wide columns need: the narrow table, with the account column as it was dragged.
        gpui_kit::VisualTestContext::from_window(handle, cx).simulate_resize(size(px(1440.), px(960.)));
        cx.run_until_parked();
        assert!(!has_header(cx, handle, 8), "the narrow table's eight columns");
        assert!((header_width(cx, handle, ACCOUNT) - widened_account).abs() < 1.);
        // Wide again: the 5-hour column is back at its dragged width.
        gpui_kit::VisualTestContext::from_window(handle, cx).simulate_resize(size(px(2600.), px(960.)));
        cx.run_until_parked();
        assert!((header_width(cx, handle, FIVE_HOUR_PERCENT) - widened_five_hour).abs() < 1.);
        assert!((header_width(cx, handle, ACCOUNT) - widened_account).abs() < 1.);
    }

    #[gpui_kit::test]
    fn unusable_saved_widths_fall_back_to_the_defaults(cx: &mut TestAppContext) {
        let settings = TempSettings::new("column-widths-bad", "{}");
        let (handle, _) = open_dashboard(cx, &settings);
        let account = header_width(cx, handle, ACCOUNT);
        std::fs::write(
            settings.0.join("dashboard.json"),
            r#"{ "version": 1, "columnWidths": { "account": "wide", "limit": 1, "gone-column": 90 } }"#,
        )
        .unwrap();
        let (reopened, _) = open_dashboard(cx, &settings);
        assert!(
            (header_width(cx, reopened, ACCOUNT) - account).abs() < 1.,
            "not a number: the default"
        );
        assert!(
            (header_width(cx, reopened, LIMIT) - 80.).abs() < 1.,
            "too narrow: held at the minimum"
        );
    }
}

/// #246: the demo's Claude account lists its windows as the provider does, 5-hour first, and its usage-table row shows
/// the weekly window; the wide table still gives each window its own columns.
#[gpui_kit::test]
fn the_claude_row_shows_the_weekly_window(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-weekly-row", "{}");
    let (handle, _) = open_dashboard(cx, &settings);
    assert_eq!(
        label(cx, handle, "used-claude-personal").as_deref(),
        Some("Weekly: 82%")
    );
    assert_eq!(
        label(cx, handle, "sparkline-claude-personal").as_deref(),
        Some("14-day sparkline: 14 samples, latest 82%")
    );
    let resets = label(cx, handle, "resets-claude-personal").unwrap_or_default();
    assert!(
        !resets.contains("1h 12m"),
        "the weekly reset, not the 5-hour one: {resets}"
    );
    // The 14-day summary reads the weekly window's stored history, which ends at 82%; the 5-hour window's ends at 64%.
    let trend = label(cx, handle, "trend-cell-claude-personal").unwrap();
    assert!(
        trend.starts_with("Claude · personal · Max 20x trend. Last 14 days: Latest 82%"),
        "{trend}"
    );

    let (wide, _) = open_dashboard_sized(cx, &settings, size(px(2600.), px(960.)));
    assert_eq!(
        label(cx, wide, "window-5h-claude-personal").as_deref(),
        Some("5-hour window: 64%")
    );
    assert_eq!(
        label(cx, wide, "window-weekly-claude-personal").as_deref(),
        Some("Weekly: 82%")
    );
    // Both windows have their own columns, so the primary-metric pair is blank for the row.
    assert_eq!(
        label(cx, wide, "percent-claude-personal").as_deref(),
        Some("Primary metric: not applicable")
    );
    assert_eq!(
        label(cx, wide, "resets-claude-personal").as_deref(),
        Some("Resets: not applicable")
    );
}

#[gpui_kit::test]
fn subscription_plans_are_visible_and_unknown_sources_explain_the_fallback(cx: &mut TestAppContext) {
    let settings = TempSettings::new("subscription-plans", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    assert_eq!(
        label(cx, handle, "account-name-claude-personal").as_deref(),
        Some("Claude · personal")
    );
    assert_eq!(
        label(cx, handle, "plan-badge-claude-personal").as_deref(),
        Some("Max 20x")
    );
    assert_eq!(
        label(cx, handle, "account-name-codex-personal").as_deref(),
        Some("ChatGPT · Codex (personal)")
    );
    assert_eq!(label(cx, handle, "plan-badge-codex-personal").as_deref(), Some("Pro"));
    let request = crate::handoff::FocusRequest {
        account: "cursor".into(),
        metric: None,
    };
    cx.update(|cx| dashboard.update(cx, |dashboard, cx| dashboard.focus_account(&request, cx)));
    cx.run_until_parked();
    assert_eq!(
        label(cx, handle, "plan-unavailable").as_deref(),
        Some("The connected usage source does not report a subscription plan.")
    );
}

#[gpui_kit::test]
fn plan_unavailability_waits_for_success_and_keeps_last_good_evidence(cx: &mut TestAppContext) {
    let settings = TempSettings::new("plan-fetch-evidence", "{}");
    let provider = FakeProvider::for_account(Provider::Codex, "plan-account", None);
    let dashboard = open_live(cx, &settings, vec![provider.clone()]);
    let handle = cx.windows()[0];
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(
        label(cx, handle, "plan-unavailable"),
        None,
        "loading is not evidence of a missing plan"
    );
    cx.run_until_parked();
    assert!(matches!(
        state(cx, &dashboard, "plan-account"),
        AccountState::Unavailable(_)
    ));
    assert_eq!(
        label(cx, handle, "plan-unavailable"),
        None,
        "neither is a first network failure"
    );
    *provider.error.lock().unwrap() = ProviderError::NotSignedIn { hint: "Sign in first." };
    refresh(cx, &dashboard);
    assert_eq!(
        label(cx, handle, "plan-unavailable"),
        None,
        "an authentication failure says nothing about the plan"
    );
    // A successful unlimited account may have no metrics, so metrics.is_empty() is not the gate.
    provider.set_empty();
    refresh(cx, &dashboard);
    assert_eq!(state(cx, &dashboard, "plan-account"), AccountState::Fresh);
    let expected = Some("The connected usage source does not report a subscription plan.".to_owned());
    assert_eq!(label(cx, handle, "plan-unavailable"), expected);
    provider.set(None);
    refresh(cx, &dashboard);
    assert!(matches!(state(cx, &dashboard, "plan-account"), AccountState::Failed(_)));
    assert_eq!(
        label(cx, handle, "plan-unavailable"),
        expected,
        "last-good data remains valid evidence"
    );
}

#[gpui_kit::test]
fn a_scheduled_plan_keeps_the_account_name_visible_in_a_normal_width_row(cx: &mut TestAppContext) {
    let settings = TempSettings::new("scheduled-plan-layout", "{}");
    let plan = "Pro → Pro Lite on Oct 26";
    let account = codexbar_core::demo::demo_accounts(chrono::Utc::now(), &chrono::Local)
        .remove(0)
        .with_plan(plan);
    let provider: Arc<dyn UsageProvider> = Arc::new(FixedProvider(vec![account]));
    let _dashboard = open_live_fixed(cx, &settings, vec![provider]);
    cx.run_until_parked();
    let handle = cx.windows()[0];
    assert_eq!(label(cx, handle, "plan-badge-codex-personal").as_deref(), Some(plan));
    assert_eq!(
        label(cx, handle, "account-name-codex-personal").as_deref(),
        Some("ChatGPT · Codex (personal)")
    );
    let width = cx
        .update_window(handle, |_, window, _| {
            f32::from(window.find("account-name-codex-personal").bounds().size.width)
        })
        .unwrap();
    assert!(width >= 30., "the plan must leave readable account text, got {width}px");
}

#[gpui_kit::test]
fn sus_rendering_and_fleet_use_the_same_forecasts_and_effective_prices(cx: &mut TestAppContext) {
    let settings = TempSettings::new("sus-rendering", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let base = "2026-10-23T14:00:00Z".parse().unwrap();
    for (phase, expected) in [
        (0, "Fleet SUS: SUS 63, red"),
        (1, "Fleet SUS: SUS 65, red"),
        (2, "Fleet SUS: SUS 72, red"),
        (4, "Fleet SUS: SUS 74, red"),
        (5, "Fleet SUS: SUS 70, red"),
        (6, "Fleet SUS: SUS 60, red"),
        (7, "Fleet SUS: SUS 60, red"),
    ] {
        cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_sus_phase(phase, base, cx)));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        assert_eq!(label(cx, handle, "fleet-sus").as_deref(), Some(expected));
        assert_eq!(
            label(cx, handle, "progress-cell-codex-personal-sus").as_deref(),
            Some(if phase == 7 {
                "Weekly: SUS 40, red"
            } else {
                "Weekly: SUS 48, red"
            })
        );
        assert_eq!(label(cx, handle, "focus-metric-1-sus").as_deref(), None);
    }
    cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_sus_phase(3, base, cx)));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(label(cx, handle, "focus-metric-1-sus").as_deref(), None);
    assert_eq!(
        label(cx, handle, "progress-cell-x-subscription-sus").as_deref(),
        Some("Tracked activity has no quota: SUS n/a, unavailable")
    );
}

#[gpui_kit::test]
fn sus_price_dialog_saves_unknown_without_changing_account_identity(cx: &mut TestAppContext) {
    let settings = TempSettings::new(
        "sus-price-editor",
        r#"{"accountConfigurationVersion":1,"accounts":[{"id":"price-account","providerId":"Codex","displayLabel":"Work","enabled":true,"authenticationMethod":"Automatic"}]}"#,
    );
    let (handle, _) = open_dashboard(cx, &settings);
    cx.update_window(handle, |_, window, cx| {
        crate::sus_price::open("price-account", window, cx)
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "sus-price-save");
    cx.update(|cx| {
        let account = SettingsHub::global(cx)
            .settings()
            .accounts()
            .iter()
            .find(|r| r.id == "price-account")
            .unwrap();
        assert_eq!(account.label, "Work");
        assert_eq!(account.sus_price.as_ref().unwrap().monthly_cents, None);
    });
    cx.update_window(handle, |_, window, cx| {
        crate::sus_price::open("price-account", window, cx)
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "sus-current-price");
    type_text(cx, handle, "200");
    click(cx, handle, "sus-next-price");
    type_text(cx, handle, "100");
    click(cx, handle, "sus-price-at");
    type_text(cx, handle, "2026-10-26T09:33:19-04:00");
    click(cx, handle, "sus-price-save");
    cx.update(|cx| {
        let account = SettingsHub::global(cx)
            .settings()
            .accounts()
            .iter()
            .find(|r| r.id == "price-account")
            .unwrap();
        let price = account.sus_price.as_ref().unwrap();
        assert_eq!(price.monthly_cents, Some(20_000));
        assert_eq!(price.scheduled.unwrap().0, Some(10_000));
    });
    cx.update_window(handle, |_, window, cx| {
        crate::sus_price::open("price-account", window, cx)
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    click(cx, handle, "sus-price-provider");
    cx.update(|cx| {
        assert!(
            SettingsHub::global(cx)
                .settings()
                .accounts()
                .iter()
                .find(|r| r.id == "price-account")
                .unwrap()
                .sus_price
                .is_none()
        )
    });
}

#[gpui_kit::test]
fn sus_overrides_follow_automatic_source_records_and_clear_without_refetch(cx: &mut TestAppContext) {
    use codexbar_core::{AccountId, AccountSnapshot, Provider, sus::Price};
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("sus-automatic-overrides", "{}");
    let (_, _) = open_dashboard(cx, &settings);
    let base = "2026-10-23T14:00:00Z".parse().unwrap();
    let fixtures = crate::sus::fixture(base, 0);
    let accounts: Vec<_> = [
        ("codex-credential-id", Provider::Codex, "automatic-codex", 1usize),
        ("claude", Provider::Claude, "automatic-claude", 0),
    ]
    .into_iter()
    .map(|(id, provider, record, index)| {
        AccountSnapshot::new(AccountId::new(id), provider, fixtures[index].metrics().to_vec(), base)
            .with_subscription_record(record.to_owned())
            .with_subscription_price(Price::fixed(20_000))
    })
    .collect();
    cx.update(|cx| {
        let mut codex = AccountRecord::new(names::CODEX, "CLI", AuthMethod::Automatic);
        codex.id = "automatic-codex".into();
        codex.sus_price = Some(Price::fixed(10_000));
        let mut claude = AccountRecord::new(names::CLAUDE, "CLI", AuthMethod::Automatic);
        claude.id = "automatic-claude".into();
        claude.sus_price = Some(Price::fixed(20_000));
        SettingsHub::update(cx, |s| {
            s.upsert(codex)?;
            s.upsert(claude)
        })
        .unwrap();
        let fleet = crate::sus::fleet(&accounts, &Default::default(), &Default::default(), base, cx);
        assert_eq!(fleet.score.unwrap().value(), 67);
        assert_eq!(fleet.subscriptions, 2);
        assert!(!fleet.equal_weights);
        let records = SettingsHub::global(cx).settings().accounts().to_vec();
        SettingsHub::update(cx, |s| {
            for mut record in records {
                record.sus_price = None;
                s.upsert(record)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            crate::sus::fleet(&accounts, &Default::default(), &Default::default(), base, cx)
                .score
                .unwrap()
                .value(),
            62
        );
        let mut unknown = SettingsHub::global(cx).settings().accounts()[0].clone();
        unknown.sus_price = Some(Price {
            monthly_cents: None,
            scheduled: None,
        });
        SettingsHub::update(cx, |s| s.upsert(unknown)).unwrap();
        assert!(crate::sus::fleet(&accounts, &Default::default(), &Default::default(), base, cx).equal_weights);
    });
}

#[gpui_kit::test]
fn fleet_counts_subscriptions_once_including_two_paid_accounts_of_one_vendor(cx: &mut TestAppContext) {
    let settings = TempSettings::new("sus-separate-subscriptions", "{}");
    let (_, _) = open_dashboard(cx, &settings);
    let base = "2026-10-23T14:00:00Z".parse().unwrap();
    let mut accounts = crate::sus::fixture(base, 5);
    accounts.push(accounts[0].clone());
    cx.update(|cx| {
        let fleet = crate::sus::fleet(&accounts, &Default::default(), &Default::default(), base, cx);
        assert_eq!(fleet.score.unwrap().value(), 70);
        assert_eq!(fleet.subscriptions, 4);
        assert!(!fleet.equal_weights);
    });
}

#[gpui_kit::test]
fn sus_legacy_ownership_checks_both_record_and_account_before_applying_price(cx: &mut TestAppContext) {
    use codexbar_core::{AccountId, AccountSnapshot, Provider, sus::Price};
    use codexbar_store::settings::{AccountRecord, AuthMethod, names};
    let settings = TempSettings::new("sus-legacy-ownership-price", "{}");
    let (_, _) = open_dashboard(cx, &settings);
    let base = "2026-10-23T14:00:00Z".parse().unwrap();
    let fixtures = crate::sus::fixture(base, 0);
    let accounts = [
        fixtures[0].clone(),
        AccountSnapshot::new(
            AccountId::new("discovered"),
            Provider::Codex,
            fixtures[1].metrics().to_vec(),
            base,
        )
        .with_subscription_price(Price::fixed(20_000)),
    ];
    cx.update(|cx| {
        let mut record = AccountRecord::new(names::CODEX, "CLI", AuthMethod::Automatic);
        record.id = "configured".into();
        record.sus_price = Some(Price::fixed(10_000));
        SettingsHub::update(cx, |settings| settings.upsert(record)).unwrap();
        // Separate singleton maps make every predicate outcome independent of hash iteration order.
        for (record, account, expected) in [
            ("other#source", "discovered", 62),
            ("configured#source", "different-account", 62),
            ("configured#source", "discovered", 67),
        ] {
            let owned = [(record.to_owned(), account.to_owned())].into_iter().collect();
            let fleet = crate::sus::fleet(&accounts, &Default::default(), &owned, base, cx);
            assert_eq!(fleet.score.unwrap().value(), expected);
            assert!(!fleet.equal_weights);
        }
    });
}

// Progress cells must not borrow their vertical alignment from an optional SUS badge (#259).
#[gpui_kit::test]
fn progress_bars_and_markers_are_centered_with_or_without_sus(cx: &mut TestAppContext) {
    let settings = TempSettings::new("progress-centering", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    cx.update(|cx| dashboard.update(cx, |d, cx| d.set_alignment_demo(cx)));
    for wide in [false, true] {
        let viewport = size(px(if wide { 2600. } else { 1440. }), px(1000.));
        gpui_kit::VisualTestContext::from_window(handle, cx).simulate_resize(viewport);
        assert_eq!(
            cx.update_window(handle, |_, window, _| window.viewport_size()).unwrap(),
            viewport
        );
        for appearance in [crate::theme::Appearance::Light, crate::theme::Appearance::Dark] {
            cx.update(|cx| crate::prefs_hub::PrefsHub::set_appearance(cx, appearance));
            cx.run_until_parked();
            cx.update_window(handle, |_, window, cx| {
                window.render_frame(cx);
                for (account, window_kind, has_sus) in [
                    ("gemini", Some("weekly"), true),
                    ("copilot-work", None, false),
                    ("openrouter", None, false),
                    ("claude-personal", Some("weekly"), true),
                    ("x-subscription", Some("weekly"), true),
                    ("codex-personal", Some("5h"), false),
                ] {
                    let id = match window_kind.filter(|_| wide) {
                        Some(kind) => format!("window-{kind}-{account}-bar"),
                        None => format!("progress-cell-{account}"),
                    };
                    let name = window.find(format!("account-name-{account}")).bounds();
                    let row = gpui_kit::test::TestQueryExt::find_all_by_role(window, gpui_kit::Role::Row)
                        .into_iter()
                        .map(|row| row.bounds())
                        .find(|row| row.contains(&name.center()))
                        .expect("the account name must belong to an actual table row");
                    assert_eq!(window.try_find(format!("{id}-sus")).is_some(), has_sus, "{id}");
                    let bar = window.find(format!("{id}-bar")).bounds();
                    assert!(bar.size.width > px(0.) && bar.size.height > px(0.));
                    let offset = f32::from(bar.center().y - row.center().y);
                    assert!(
                        offset.abs() <= 1.,
                        "{id}, wide={wide}, {appearance:?}: bar is {offset}px from row center; bar={bar:?}, row={row:?}"
                    );
                    for marker in ["limit", "projected"] {
                        let tick = window.try_find(format!("{id}-{marker}"));
                        let expected = match marker {
                            "limit" => account != "openrouter",
                            _ => matches!(
                                account,
                                "copilot-work" | "claude-personal" | "codex-personal" | "gemini" | "x-subscription"
                            ),
                        };
                        assert_eq!(tick.is_some(), expected, "{id}-{marker} must retain its visibility");
                        if let Some(tick) = tick {
                            let tick = tick.bounds();
                            let offset = f32::from(tick.center().y - row.center().y);
                            assert!(offset.abs() <= 1., "{id}-{marker}: tick is {offset}px from row center");
                            assert!(
                                tick.top() < bar.top() && tick.bottom() > bar.bottom(),
                                "marker overhang retained"
                            );
                        }
                    }
                }
            })
            .unwrap();
        }
    }
}

/// #262: the same CLI-derived weekly forecast reaches the row, marker, ring and SUS in both layouts.
#[gpui_kit::test]
fn gemini_models_weekly_is_firm_after_one_hour(cx: &mut TestAppContext) {
    let settings = TempSettings::new("gemini-weekly-maturity", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    for wide in [false, true] {
        gpui_kit::VisualTestContext::from_window(handle, cx)
            .simulate_resize(size(px(if wide { 2600. } else { 1440. }), px(1000.)));
        for mature in [false, true] {
            cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_gemini_weekly(mature, cx)));
            cx.run_until_parked();
            cx.update_window(handle, |_, window, cx| window.render_frame(cx))
                .unwrap();
            let used = if wide { "window-weekly-gemini" } else { "used-gemini" };
            let bar = if wide {
                "window-weekly-gemini-bar"
            } else {
                "progress-cell-gemini"
            };
            let forecast = if wide {
                "window-weekly-gemini-at-reset"
            } else {
                "at-reset-gemini"
            };
            assert_eq!(label(cx, handle, used).as_deref(), Some("Gemini Models weekly: 3%"));
            assert_eq!(
                label(
                    cx,
                    handle,
                    if wide {
                        "window-weekly-gemini-bar-sus"
                    } else {
                        "progress-cell-gemini-sus"
                    }
                )
                .as_deref(),
                Some("Gemini Models weekly: SUS 42, red")
            );
            assert_eq!(
                label(cx, handle, forecast).as_deref(),
                Some("Gemini Models weekly: 42% at reset")
            );
            let ring = label(cx, handle, "focus-share").unwrap();
            assert!(ring.starts_with("Gemini Models weekly: 3% used"), "{ring}");
            assert!(ring.contains("42% at reset"), "{ring}");
            assert_eq!(
                label(cx, handle, "sparkline-gemini").as_deref(),
                Some("14-day sparkline: 3 samples, latest 3%")
            );
            let resets = if wide {
                "window-weekly-gemini-resets"
            } else {
                "resets-gemini"
            };
            assert!(label(cx, handle, resets).unwrap().ends_with("in 7d"));
            cx.update_window(handle, |_, window, _| {
                assert!(window.try_find(format!("{bar}-projected")).is_some());
                assert!(window.try_find("window-5h-gemini-bar-sus").is_none());
            })
            .unwrap();
        }
    }
}

/// A Claude week through the real parser: an uncolored early estimate before one hour, then the firm,
/// banded score with its forecast, in both layouts.
#[gpui_kit::test]
fn claude_weekly_sus_is_early_on_usage_and_firm_from_one_hour(cx: &mut TestAppContext) {
    use chrono::Duration as Age;
    let settings = TempSettings::new("claude-weekly-early", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    for wide in [false, true] {
        gpui_kit::VisualTestContext::from_window(handle, cx)
            .simulate_resize(size(px(if wide { 2600. } else { 1440. }), px(1000.)));
        for (age, sus, forecast) in [
            (
                Age::minutes(59),
                "Weekly: SUS 7 early, early estimate",
                Some("Weekly: 1367% early at reset"),
            ),
            (
                Age::hours(1),
                "Weekly: SUS 7, red",
                Some("Weekly: 1344% at reset · runs out in 11h 30m"),
            ),
            (
                Age::hours(12) - Age::minutes(1),
                "Weekly: SUS 89, yellow",
                Some("Weekly: 112% at reset · runs out in 5d 17h"),
            ),
            (
                Age::hours(12),
                "Weekly: SUS 89, yellow",
                Some("Weekly: 112% at reset · runs out in 5d 18h"),
            ),
            (
                Age::hours(15) + Age::minutes(55),
                "Weekly: SUS 84, yellow",
                Some("Weekly: 84% at reset"),
            ),
        ] {
            cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_claude_weekly(age, cx)));
            cx.run_until_parked();
            cx.update_window(handle, |_, window, cx| window.render_frame(cx))
                .unwrap();
            let (badge, at_reset) = if wide {
                ("window-weekly-claude-bar-sus", "window-weekly-claude-at-reset")
            } else {
                ("focus-metric-1-sus", "focus-metric-1-at-reset")
            };
            assert_eq!(label(cx, handle, badge).as_deref(), Some(sus), "{age} wide={wide}");
            if wide {
                assert_eq!(
                    label(cx, handle, at_reset).as_deref(),
                    Some(forecast.unwrap_or("Weekly at reset: no forecast")),
                    "{age}"
                );
            }
        }
    }
}

/// Explicit, read-only Windows qualification. No GPUI app/window is created by this ordinary Rust test.
#[test]
#[ignore = "requires an explicitly authorized local snapshot directory"]
fn live_gemini_status_from_saved_provider_data() {
    let dir = std::env::var_os("CODEXBAR_GEMINI_DIAGNOSTIC_DIR").expect("set the authorized snapshot directory");
    // This uses the app's hidden, bounded, zero-turn CLI path. Only recognized quota fields may be printed.
    struct QuotaDiagnostic;
    impl codexbar_providers::CommandRunner for QuotaDiagnostic {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            timeout: Duration,
        ) -> Result<codexbar_providers::CommandOutput, codexbar_providers::CommandError> {
            let result = codexbar_providers::gemini_coding::CliRunner.run(program, args, timeout)?;
            if args.first() == Some(&"-p")
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(&result.stdout)
            {
                let buckets: Vec<_>=value.pointer("/command/data/groups").and_then(|v|v.as_array()).into_iter().flatten()
                        .filter_map(|g|g["buckets"].as_array()).flatten().filter_map(|b| {
                            let id=b["id"].as_str()?;
                            if !["gemini-weekly","gemini-5h","gemini-argon-wtu-weekly","3p-weekly","3p-5h"].contains(&id){return None;}
                            let reset=b["reset_time"].as_str().and_then(|s|chrono::DateTime::parse_from_rfc3339(s).ok());
                            Some(serde_json::json!({"id":id,"remaining_fraction":b["remaining_fraction"].as_f64(),
                                "reset_time":reset,"window":b["window"].as_str().filter(|w|["weekly","5h"].contains(w)),"disabled":b["disabled"].as_bool()}))
                        }).collect();
                println!(
                    "sanitized CLI quotas: {}",
                    serde_json::json!({"success":result.success,"zeroTurns":value["num_turns"]==0,"buckets":buckets})
                );
            }
            Ok(result)
        }
    }
    let cli_now = chrono::Utc::now();
    match codexbar_providers::gemini_coding::fetch(&QuotaDiagnostic, cli_now) {
        Ok(usage) => {
            let live = AccountSnapshot::new(
                AccountId::new("gemini-diagnostic"),
                Provider::Gemini,
                usage.metrics,
                cli_now,
            );
            assert_gemini_status_policy(&live, cli_now);
            println!(
                "live CLI policy verified: Models only, SUS {:?}, risk {:?}",
                codexbar_core::sus::subscription_score(&live, cli_now).map(|s| s.value()),
                live.assess(cli_now).severity()
            );
        }
        Err(error) => println!("live CLI unavailable: {error:?}; the saved snapshot qualification follows"),
    }
    let accounts = codexbar_store::snapshots::load_snapshots(std::path::Path::new(&dir));
    let account = accounts
        .iter()
        .find(|a| a.provider() == Provider::Gemini)
        .expect("Gemini snapshot missing");
    let now = chrono::Utc::now();
    assert_gemini_status_policy(account, now);
    let metric = crate::account_table::row_metric(account);
    println!(
        "{}",
        serde_json::json!({
            "fetchedAt":account.fetched_at(), "rowMetric":metric.map(|m| m.key()),
            "used":metric.and_then(|m| m.used_fraction()),
            "projected":metric.and_then(|m| m.projected_at_reset(now)),
            "sus":codexbar_core::sus::subscription_score(account, now).map(|s| s.value()),
            "risk":format!("{:?}",account.assess(now).severity()),
            "availableMetricKeys":account.metrics().iter().map(|m| m.key()).collect::<Vec<_>>()
        })
    );
    let missing = codexbar_core::AccountSnapshot::new(
        codexbar_core::AccountId::new("gemini"),
        Provider::Gemini,
        account
            .metrics()
            .iter()
            .filter(|m| m.key() != "gemini-models-weekly")
            .cloned()
            .collect(),
        account.fetched_at(),
    );
    assert_gemini_status_policy(&missing, now);
    assert!(crate::account_table::row_metric(&missing).is_none());
    assert_eq!(missing.assess(now).severity(), codexbar_core::Severity::Normal);
    assert_eq!(codexbar_core::sus::subscription_score(&missing, now), None);
    println!("missing Models weekly: row n/a, SUS n/a, Normal risk, no alerts");
}

fn assert_gemini_status_policy(account: &codexbar_core::AccountSnapshot, now: chrono::DateTime<chrono::Utc>) {
    let model = account
        .metrics()
        .iter()
        .find(|m| matches!(m, codexbar_core::Metric::Window { .. }) && m.key() == "gemini-models-weekly");
    assert_eq!(
        crate::account_table::row_metric(account).map(|m| m.key()),
        model.map(|m| m.key())
    );
    assert_eq!(
        codexbar_core::sus::subscription_score(account, now),
        model.and_then(|m| codexbar_core::sus::weekly(m, now))
    );
    assert_eq!(
        account.assess(now),
        model.map(|m| codexbar_core::assess(m, now)).unwrap_or_default()
    );
    let settings = codexbar_core::alerts::AlertSettings {
        enabled: true,
        ..Default::default()
    };
    let alerts = codexbar_core::alerts::evaluate(&settings, &Default::default(), std::slice::from_ref(account), now);
    assert!(alerts.notify.iter().all(|a| a.metric == "Gemini Models weekly"));
    assert!(
        codexbar_core::alerts::account_alerts(&settings, &Default::default(), account, now)
            .iter()
            .all(|a| a.metric == "Gemini Models weekly")
    );
}

#[gpui_kit::test]
fn gemini_status_never_substitutes_argon_across_missing_and_late_models(cx: &mut TestAppContext) {
    let settings = TempSettings::new("gemini-status-pool", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    for wide in [false, true] {
        gpui_kit::VisualTestContext::from_window(handle, cx)
            .simulate_resize(size(px(if wide { 2600. } else { 1440. }), px(1000.)));
        for present in [false, true, false, true] {
            cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_gemini_status(present, cx)));
            cx.run_until_parked();
            cx.update_window(handle, |_, w, cx| w.render_frame(cx)).unwrap();
            let used = if wide { "window-weekly-gemini" } else { "used-gemini" };
            let text = label(cx, handle, used).unwrap();
            assert!(
                if present {
                    text == "Gemini Models weekly: 3%"
                } else {
                    text.contains(if wide { "not applicable" } else { "n/a" })
                },
                "{text}"
            );
            let badge = if wide {
                "window-weekly-gemini-bar-sus"
            } else {
                "progress-cell-gemini-sus"
            };
            assert_eq!(
                label(cx, handle, badge).as_deref(),
                Some(if present {
                    "Gemini Models weekly: SUS 25, red"
                } else {
                    "Quota unavailable: SUS n/a, unavailable"
                })
            );
            assert_eq!(label(cx, handle, "fleet-sus").unwrap().contains("SUS 25"), present);
            assert!(
                label(cx, handle, "severity-tag-gemini").is_none(),
                "unused Argon must not raise account risk"
            );
            assert!(
                label(cx, handle, "focus-metric-2-sus").is_none(),
                "Argon is informational"
            );
            assert_eq!(
                label(cx, handle, "gemini-models-weekly-unavailable").is_some(),
                !present
            );
        }
    }
}

#[test]
fn saved_home_quota_shape_uses_models_for_status_and_widgets_only() {
    let settings = TempSettings::new("home-quota-policy", "{}");
    std::fs::write(
        settings.0.join("snapshots.json"),
        include_str!("../fixtures/gemini-home-snapshot-20261023.json"),
    )
    .unwrap();
    let account = codexbar_store::snapshots::load_snapshots(&settings.0).remove(0);
    let now = account.fetched_at();
    assert_gemini_status_policy(&account, now);
    assert_eq!(
        codexbar_core::sus::subscription_score(&account, now).unwrap().value(),
        25
    );
    assert_eq!(account.assess(now).severity(), codexbar_core::Severity::Normal);
    let snapshot = crate::widget_feed::build(&[account], &Default::default(), &Default::default(), now);
    assert!(snapshot.accounts[0].status.is_none());
    let argon = snapshot.accounts[0]
        .metrics
        .iter()
        .find(|m| m.key == "argon-weekly")
        .unwrap();
    assert!(argon.status.is_none());
    assert!(argon.sus.is_none());
    assert!(!argon.sus_eligible);
    let models = snapshot.accounts[0]
        .metrics
        .iter()
        .find(|m| m.key == "gemini-models-weekly")
        .unwrap();
    assert_eq!(models.sus, Some(25));
    assert!(models.sus_eligible);
}

/// The same producer and fixed clocks used for native capture exercise the real table and detail renderers.
#[gpui_kit::test]
fn muse_allowance_states_render_in_both_table_layouts_without_invented_capacity(cx: &mut TestAppContext) {
    let settings = TempSettings::new("muse-allowance-presentation", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    for wide in [false, true] {
        gpui_kit::VisualTestContext::from_window(handle, cx)
            .simulate_resize(size(px(if wide { 2600. } else { 1440. }), px(1000.)));
        for state in [
            "measured",
            "partial",
            "exhausted",
            "null",
            "stale",
            "timeout",
            "reset-before",
            "reset-after",
        ] {
            cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_muse(state, cx)));
            cx.run_until_parked();
            let note = label(cx, handle, "muse-quota-note").unwrap();
            assert!(note.contains("Billing mode and model scope unknown"));
            assert!(!exists(cx, handle, "fleet-sus-100"));
            let unavailable = matches!(state, "null");
            let last_known = matches!(state, "stale" | "timeout");
            let row_state = label(cx, handle, "state-muse-demo");
            assert_eq!(
                row_state.as_ref().is_some_and(|s| s.contains("Stale")),
                last_known,
                "{state}: {row_state:?}"
            );
            if !wide {
                let used = label(cx, handle, "used-muse-demo").unwrap();
                assert!(
                    if unavailable {
                        used.contains("n/a")
                    } else {
                        used.contains('%')
                    },
                    "{state}: {used}"
                );
                let forecast = label(cx, handle, "at-reset-muse-demo");
                if state == "stale" {
                    assert!(forecast.unwrap().contains("forecast unavailable"));
                }
                if state == "reset-after" {
                    assert!(used.starts_with("Weekly: 5%"), "{used}");
                }
            }
            if state == "partial" || unavailable || state == "reset-after" {
                assert!(note.contains("5-hour: n/a"));
            }
            if unavailable {
                assert!(note.contains("Weekly: n/a"));
            }
        }
    }
}

#[gpui_kit::test]
fn muse_settings_add_edit_and_single_cli_adapter_need_no_credentials(cx: &mut TestAppContext) {
    let settings = TempSettings::new("muse-settings-cli", "{}");
    let handle = open_settings_page(cx, &settings, MemoryCredentialStore::default(), 1);
    cx.update_window(handle, |_, window, cx| {
        window.within("settings-sidebar").click("0-1-13", cx)
    })
    .unwrap();
    cx.run_until_parked();
    click(cx, handle, "add-MuseCode");
    type_text(cx, handle, "Synthetic Demo");
    click(cx, handle, "account-save");
    let saved = saved_settings(&settings);
    let record = saved.accounts().iter().find(|a| a.provider == "MuseCode").unwrap();
    assert_eq!(record.method, codexbar_store::settings::AuthMethod::CommandLine);
    assert_eq!(secret_of(cx, &record.id), None);
    click(cx, handle, format!("edit-{}", record.id));
    type_text(cx, handle, "Renamed Demo");
    click(cx, handle, "account-save");
    assert_eq!(saved_settings(&settings).accounts()[0].label, "Renamed Demo");
    assert!(!exists(cx, handle, "account-save"));
}

struct MuseParsedFixture {
    stale: bool,
}
impl UsageProvider for MuseParsedFixture {
    fn name(&self) -> &'static str {
        "Muse Code"
    }
    fn account_id(&self) -> Option<&str> {
        Some("muse-demo")
    }
    fn fetch(&self, now: chrono::DateTime<chrono::Utc>) -> Result<Vec<AccountSnapshot>, ProviderError> {
        let age = chrono::Duration::seconds(if self.stale { 480 } else { 60 });
        let observed = now - age;
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../../codexbar-providers/fixtures/muse/measured.json")).unwrap();
        value["allowance"]["asOfMs"] = serde_json::json!(observed.timestamp_millis());
        value["allowance"]["window"]["resetsAtMs"] =
            serde_json::json!((observed + chrono::Duration::hours(4)).timestamp_millis());
        value["allowance"]["weekly"]["resetsAtMs"] =
            serde_json::json!((observed + chrono::Duration::days(6)).timestamp_millis());
        codexbar_providers::muse::parse(&value.to_string(), now, "muse-demo", "Synthetic Demo").map(|a| vec![a])
    }
}

#[gpui_kit::test]
fn muse_source_age_reaches_live_refresh_state_and_saved_observation(cx: &mut TestAppContext) {
    for stale in [false, true] {
        let settings = TempSettings::new(if stale { "muse-live-old" } else { "muse-live-fresh" }, "{}");
        let dashboard = open_live_fixed(cx, &settings, vec![Arc::new(MuseParsedFixture { stale })]);
        cx.run_until_parked();
        assert_eq!(
            matches!(state(cx, &dashboard, "muse-demo"), AccountState::Failed(_)),
            stale
        );
        let saved = codexbar_store::snapshots::load_snapshots(&settings.0);
        assert_eq!(saved.len(), 1);
        assert_eq!(
            (saved[0].fetched_at() - saved[0].observed_at().unwrap()).num_seconds(),
            if stale { 480 } else { 60 }
        );
        assert_eq!(saved[0].allowance_source(), Some("mint"));
    }
}

#[gpui_kit::test]
fn cached_muse_alert_context_matches_source_assessment_but_reset_countdown_uses_wall_time(cx: &mut TestAppContext) {
    let settings = TempSettings::new("muse-cached-alert-clock", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_muse("cached-alert", cx)));
    cx.run_until_parked();
    let alert = label(cx, handle, "alert-strongest").unwrap();
    assert!(alert.starts_with("Limit soon (projected): 5-hour window."), "{alert}");
    assert!(alert.contains("resets in 1h 55m"), "{alert}");
    assert!(alert.contains("2m early"), "{alert}");
    assert!(!alert.contains("99%"), "{alert}");
    assert!(
        label(cx, handle, "projected-status")
            .unwrap()
            .contains("observed usage alone is Normal")
    );
    let reset = label(cx, handle, "at-reset-muse-demo").unwrap();
    assert!(
        reset.contains("runs out in 1h 53m"),
        "relative forecast must count from wall time: {reset}"
    );
    assert!(exists(cx, handle, "focus-history-card-takeaway"));
    // #279: wide, the 5-hour forecast moves to the window's own column and the primary one is blank.
    gpui_kit::VisualTestContext::from_window(handle, cx).simulate_resize(size(px(2600.), px(1000.)));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let wide = label(cx, handle, "window-5h-muse-demo-at-reset").unwrap();
    assert!(wide.contains("runs out in 1h 53m"), "{wide}");
    let primary = label(cx, handle, "at-reset-muse-demo").unwrap();
    assert!(!primary.contains("runs out"), "{primary}");
    let account = cx.update(|cx| dashboard.read(cx).account("muse-demo").unwrap().clone());
    assert_eq!(account.observed_at(), Some(crate::muse_fixture::base()));
    assert_eq!(
        account.fetched_at(),
        crate::muse_fixture::base() + chrono::Duration::minutes(1)
    );
}

#[gpui_kit::test]
fn claude_weekly_only_refresh_falls_back_and_restores_session(cx: &mut TestAppContext) {
    let settings = TempSettings::new("claude-ultra-transition", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    gpui_kit::VisualTestContext::from_window(handle, cx).simulate_resize(size(px(2600.), px(1000.)));
    for state in ["finite", "weekly", "restored", "max", "unknown"] {
        cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_claude_ultra(state, cx)));
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        let ring = label(cx, handle, "focus-share").unwrap();
        if matches!(state, "weekly" | "unknown") {
            assert!(ring.contains("Weekly"), "{state}: {ring}");
            assert_eq!(
                label(cx, handle, "window-5h-claude-bar").as_deref(),
                Some("Claude 5-hour limit: unknown/unavailable")
            );
            assert_eq!(
                label(cx, handle, "window-5h-claude-resets").as_deref(),
                Some("Claude 5-hour limit: unknown/unavailable")
            );
        } else {
            assert!(!label(cx, handle, "window-5h-claude-bar").unwrap().contains("unknown"));
        }
        assert!(!ring.contains("No 5-hour limit"));
    }
}

/// #312: provider dates half an hour before the last one chrono holds, shown through the real views in a fixed zone
/// east of UTC, beside an ordinary window and balance, and in the machine's own zone, as `capture_far_dates` sets up
/// for the screenshots.
#[gpui_kit::test]
fn far_dates_east_of_utc_show_no_date_and_leave_the_others(cx: &mut TestAppContext) {
    let settings = TempSettings::new("far-dates", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    let tokyo = chrono::FixedOffset::east_opt(9 * 3600).unwrap();
    let show = |cx: &mut TestAppContext, zone, sibling, view| {
        cx.update(|cx| {
            dashboard.update(cx, |d, cx| {
                d.capture_far_dates(zone, sibling, cx);
                d.show_view(view, cx);
            })
        });
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
    };

    // East of UTC the far dates are no date; the ordinary balance and window read as always.
    let row = |cx: &mut TestAppContext, name: &str| {
        let rows = spend_rows(cx, "balance-row");
        rows.into_iter().find(|row| row.contains(name)).unwrap_or_default()
    };
    show(cx, Some(tokyo), true, DashboardView::Spend);
    let far = row(cx, "Far run-out");
    assert!(far.ends_with("No spending rate known yet"), "{far}");
    let ordinary = row(cx, "Ordinary");
    // The Spend view counts days from the real clock, so only the fixed date is checked: $21 at $1 a day from the
    // fixture's Nov 6 12:00 UTC runs out at 12:00 UTC on Nov 27 (21:00 in Tokyo). Before that moment the row reads
    // "until Nov 27"; from it, "Expected to have run out by Nov 27".
    assert!(ordinary.ends_with("Nov 27"), "{ordinary}");
    let first = label(cx, handle, "spend-runs-out-first").unwrap();
    assert!(first.contains("Ordinary") && first.ends_with("Nov 27"), "{first}");
    show(cx, Some(tokyo), true, DashboardView::Usage);
    assert!(visible(cx, handle, "focus-bar-card-0") && visible(cx, handle, "focus-bar-card-1"));

    // Alone, the far balance leaves no "Runs out first" total.
    show(cx, Some(tokyo), false, DashboardView::Spend);
    assert!(row(cx, "Far run-out").ends_with("No spending rate known yet"));
    assert_eq!(label(cx, handle, "spend-runs-out-first"), None);

    // Without a capture zone the views show the machine's own zone; at UTC or west of it, the far date fits.
    show(cx, None, true, DashboardView::Spend);
    let local = row(cx, "Far run-out");
    if chrono::Local::now().offset().local_minus_utc() <= 0 {
        assert!(local.contains("until Dec 31"), "{local}");
    }
    // In the machine's zone the run-out day is that moment's local date, Nov 26, 27 or 28 by the zone, worded before or
    // after the real clock has passed it.
    let run_out: chrono::DateTime<chrono::Utc> = "2026-11-27T12:00:00Z".parse().unwrap();
    let day = format!("Nov {}", chrono::Datelike::day(&run_out.with_timezone(&chrono::Local)));
    let ordinary = row(cx, "Ordinary");
    assert!(
        ordinary.ends_with(&format!("until {day}")) || ordinary.ends_with(&format!("run out by {day}")),
        "{ordinary}, expected {day}"
    );
}

/// #318: a Copilot account 740 premium requests past its 3,000 allowance reads 3,740 in the Usage table and stays
/// limit reached, beside one exactly at it, through the real parser as `capture_copilot_overage` sets up for the
/// screenshots.
#[gpui_kit::test]
fn copilot_quota_past_its_allowance_shows_the_overage_and_stays_limit_reached(cx: &mut TestAppContext) {
    let settings = TempSettings::new("copilot-overage", "{}");
    let (handle, dashboard) = open_dashboard(cx, &settings);
    cx.update(|cx| dashboard.update(cx, |d, cx| d.capture_copilot_overage(cx)));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();

    assert_eq!(
        label(cx, handle, "used-copilot-over-allowance").as_deref(),
        Some("3,000 requests: 3,740")
    );
    assert_eq!(
        label(cx, handle, "used-copilot-at-allowance").as_deref(),
        Some("3,000 requests: 3,000")
    );
    // Both stay limit reached. The forecast follows the pace of what was used, so the account past its allowance
    // projects further past it than the one at it, 19.5 days into the month.
    assert_eq!(
        label(cx, handle, "progress-cell-copilot-over-allowance").as_deref(),
        Some("100% used, 174% at reset · limit reached")
    );
    assert_eq!(
        label(cx, handle, "progress-cell-copilot-at-allowance").as_deref(),
        Some("100% used, 159% at reset · limit reached")
    );
    // A used-up limit has no pill, past it or at it (#150).
    assert!(label(cx, handle, "severity-tag-copilot-over-allowance").is_none());
    assert!(label(cx, handle, "severity-tag-copilot-at-allowance").is_none());
}
