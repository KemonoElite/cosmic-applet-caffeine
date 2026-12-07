use std::borrow::Cow;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use cosmic::app::Core;
use cosmic::cosmic_theme::Spacing;
use cosmic::iced::window::Id;
use cosmic::iced::{Subscription, Task};
use cosmic::surface::action::{app_popup, destroy_popup};
use cosmic::surface::surface_task;
use cosmic::widget::{divider, mouse_area, settings, text, toggler, Column};
use cosmic::Element;
use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::blocking::Connection;
use zbus::zvariant::OwnedFd as ZbusFd;

use crate::config::{Settings, SettingsStore};
use crate::fl;

const APP_ID: &str = "com.github.codevardhan.caffeine-applet";
const ICON_ON: &str = "com.github.codevardhan.caffeine-applet.On";
const ICON_OFF: &str = "com.github.codevardhan.caffeine-applet.Off";
const SETTINGS_VERSION: u64 = 1;

const INHIBITOR_NAME: &str = "Caffeine Applet";
const SESSION_REASON: &str = "Caffeine session active";

const SCREENSAVER_NAME: &str = "org.freedesktop.ScreenSaver";
/// cosmic-idle serves the interface at both paths; other desktops serve one.
const SCREENSAVER_PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];
/// zbus has no method timeout by default, and these calls run on the UI thread,
/// so a wedged screensaver service would otherwise hang the whole panel.
const SCREENSAVER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a caffeine session should stay active for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaffeineDuration {
    Minutes(u32),
    Indefinite,
}

impl CaffeineDuration {
    /// Whole hours read as hours, anything else as minutes. The plural form is
    /// chosen by the `.ftl`, so other languages need no code change.
    fn label(self) -> String {
        match self {
            Self::Minutes(minutes) if minutes % 60 == 0 => {
                let hours: u32 = minutes / 60;
                fl!("duration-hours", hours = hours)
            }
            Self::Minutes(minutes) => fl!("duration-minutes", minutes = minutes),
            Self::Indefinite => fl!("duration-indefinite"),
        }
    }

    fn duration(self) -> Option<Duration> {
        match self {
            Self::Minutes(minutes) => Some(Duration::from_secs(u64::from(minutes) * 60)),
            Self::Indefinite => None,
        }
    }
}

/// Minutes left until `deadline`, rounded up so a running timer never reads zero early.
fn countdown(deadline: Instant, now: Instant) -> String {
    let remaining = deadline.saturating_duration_since(now);
    let whole_seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
    fl!("countdown-minutes", minutes = whole_seconds.div_ceil(60))
}

/// Inline diagnostic text, padded to line up with the rows above it.
fn error_row<'a>(message: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    cosmic::applet::padded_control(text::body(message)).into()
}

/// Takes a logind inhibitor lock, which stays held for as long as the returned fd is open.
fn logind_inhibit(what: &str, why: &str) -> zbus::Result<OwnedFd> {
    let fd: ZbusFd = Connection::system()?
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &(what, INHIBITOR_NAME, why, "block"),
        )?
        .body()
        .deserialize()?;
    Ok(fd.into())
}

/// Blocks idle actions and suspend for the duration of a Caffeine session.
fn acquire_inhibit() -> zbus::Result<OwnedFd> {
    logind_inhibit("idle:sleep", SESSION_REASON)
}

/// Blocks suspend and logind's reaction to closing the lid.
fn acquire_lid_inhibit() -> zbus::Result<OwnedFd> {
    logind_inhibit("sleep:handle-lid-switch", "Keep awake with lid closed")
}

/// A live `org.freedesktop.ScreenSaver` inhibit, released on drop.
///
/// Owns its bus connection on purpose: cosmic-idle discards every inhibitor
/// whose unique bus name disappears, so closing the connection releases the
/// inhibit even if `UnInhibit` fails or the process is killed before `Drop`
/// runs. Not `Clone`, because a clone's drop would retire a cookie the original
/// still holds.
#[derive(Debug)]
struct ScreenSaverInhibit {
    conn: Connection,
    cookie: u32,
    /// The entry of [`SCREENSAVER_PATHS`] that answered, so `UnInhibit` reaches the same object.
    path: &'static str,
}

impl Drop for ScreenSaverInhibit {
    fn drop(&mut self) {
        if let Err(err) = self.conn.call_method(
            Some(SCREENSAVER_NAME),
            self.path,
            Some(SCREENSAVER_NAME),
            "UnInhibit",
            &(self.cookie,),
        ) {
            eprintln!(
                "Failed to release the screensaver inhibit (closing the bus connection instead): {err}"
            );
        }
    }
}

/// Asks the session's screensaver service to suppress blanking, locking and sleep.
///
/// On COSMIC this is the call that does the work: cosmic-idle ignores logind
/// inhibitors, but one screensaver inhibit stops the timers behind screen-off,
/// auto-lock and auto-suspend alike.
fn acquire_screensaver_inhibit() -> zbus::Result<ScreenSaverInhibit> {
    let conn = ConnectionBuilder::session()?
        .method_timeout(SCREENSAVER_TIMEOUT)
        .build()?;
    let inhibit_at = |path: &'static str| {
        conn.call_method(
            Some(SCREENSAVER_NAME),
            path,
            Some(SCREENSAVER_NAME),
            "Inhibit",
            &(INHIBITOR_NAME, SESSION_REASON),
        )
        .map(|reply| (path, reply))
    };
    let [primary, fallback] = SCREENSAVER_PATHS;
    let (path, reply) = inhibit_at(primary).or_else(|_| inhibit_at(fallback))?;
    let cookie: u32 = reply.body().deserialize()?;
    Ok(ScreenSaverInhibit { conn, cookie, path })
}

#[derive(Default)]
pub struct CaffeineApplet {
    core: Core,
    config: Option<SettingsStore>,
    settings: Settings,
    config_error: Option<String>,
    popup: Option<Id>,
    inhibit_fd: Option<OwnedFd>,
    screensaver_inhibit: Option<ScreenSaverInhibit>,
    inhibit_error: Option<String>,
    lid_inhibit_fd: Option<OwnedFd>,
    lid_inhibit_error: Option<String>,
    active_choice: Option<CaffeineDuration>,
    deadline: Option<Instant>,
}

#[derive(Clone, Debug)]
pub enum Message {
    PopupClosed(Id),
    TogglePopup,
    Enable(CaffeineDuration),
    Disable,
    ToggleInhibit,
    ToggleLidInhibit(bool),
    Tick,
}

impl cosmic::Application for CaffeineApplet {
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: Self::Flags) -> (Self, Task<cosmic::Action<Self::Message>>) {
        let mut applet = Self {
            core,
            ..Default::default()
        };
        match SettingsStore::new(APP_ID, SETTINGS_VERSION) {
            Ok(config) => {
                applet.config = Some(config);
                applet.reload_settings();
            }
            Err(err) => {
                applet.config_error = Some(fl!("error-open-settings", error = err.to_string()));
            }
        }
        (applet, Task::none())
    }

    fn on_close_requested(&self, id: Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn update(&mut self, message: Self::Message) -> Task<cosmic::Action<Self::Message>> {
        match message {
            Message::PopupClosed(id) => {
                if self.popup == Some(id) {
                    self.popup = None;
                }
            }
            Message::TogglePopup => return self.toggle_popup(),
            Message::Enable(choice) => {
                if self.enable(choice) {
                    return self.close_popup();
                }
            }
            Message::Disable => {
                self.disable();
                return self.close_popup();
            }
            Message::ToggleInhibit => {
                if self.is_active() {
                    self.disable();
                } else {
                    self.reload_settings();
                    self.enable(self.default_choice());
                }
            }
            Message::ToggleLidInhibit(true) => {
                if self.settings.dangerous_enable_closed_lid_control
                    && self.lid_inhibit_fd.is_none()
                {
                    self.finish_lid_inhibit(acquire_lid_inhibit());
                }
            }
            Message::ToggleLidInhibit(false) => self.release_lid_inhibit(),
            Message::Tick => {
                if self
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.disable();
                }
            }
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        if self.deadline.is_some() {
            cosmic::iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick)
        } else {
            Subscription::none()
        }
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let icon = if self.is_active() || self.lid_inhibit_fd.is_some() {
            ICON_ON
        } else {
            ICON_OFF
        };
        // `icon_button` matches the official applets' geometry and styling. It
        // only captures left-click, so right-click falls through to `mouse_area`.
        mouse_area(
            self.core
                .applet
                .icon_button(icon)
                .on_press(Message::ToggleInhibit),
        )
        .on_right_press(Message::TogglePopup)
        .into()
    }

    fn view_window(&self, _id: Id) -> Element<'_, Self::Message> {
        self.core.applet.popup_container(self.menu_content()).into()
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}

impl CaffeineApplet {
    fn reload_settings(&mut self) {
        let Some(config) = &self.config else { return };
        match Settings::load(config) {
            Ok(settings) => {
                if !settings.dangerous_enable_closed_lid_control {
                    self.release_lid_inhibit();
                }
                self.settings = settings;
                self.config_error = None;
            }
            Err(err) => {
                self.config_error = Some(fl!("error-load-settings", error = err.to_string()));
            }
        }
    }

    /// Opens the popup through libcosmic's surface actions rather than iced's
    /// raw `get_popup`, so libcosmic tracks it and applies the theme's blur.
    fn toggle_popup(&mut self) -> Task<cosmic::Action<Message>> {
        if let Some(id) = self.popup.take() {
            return surface_task(destroy_popup(id));
        }
        let Some(parent) = self.core.main_window_id() else {
            return Task::none();
        };
        self.reload_settings();
        surface_task(app_popup::<Self>(
            |_| cosmic::surface::action::LiveSettings::default(),
            move |app: &mut Self| {
                let id = Id::unique();
                app.popup = Some(id);
                app.core
                    .applet
                    .get_popup_settings(parent, id, None, None, None)
            },
            None,
        ))
    }

    fn close_popup(&mut self) -> Task<cosmic::Action<Message>> {
        self.popup
            .take()
            .map_or_else(Task::none, |id| surface_task(destroy_popup(id)))
    }

    fn default_choice(&self) -> CaffeineDuration {
        self.settings
            .default_duration_minutes
            .map_or(CaffeineDuration::Indefinite, CaffeineDuration::Minutes)
    }

    fn choices(&self) -> Vec<CaffeineDuration> {
        let mut choices: Vec<_> = self
            .settings
            .duration_minutes
            .iter()
            .copied()
            .map(CaffeineDuration::Minutes)
            .collect();
        // Editing presets must not hide a session that is already running.
        if let Some(choice @ CaffeineDuration::Minutes(_)) = self.active_choice {
            if !choices.contains(&choice) {
                choices.insert(0, choice);
            }
        }
        choices.push(CaffeineDuration::Indefinite);
        choices
    }

    fn choice_label(&self, choice: CaffeineDuration, now: Instant) -> String {
        if self.active_choice != Some(choice) {
            return choice.label();
        }
        match self.deadline {
            Some(deadline) => fl!(
                "choice-active-timed",
                label = choice.label(),
                remaining = countdown(deadline, now)
            ),
            None => fl!("choice-active-indefinite", label = choice.label()),
        }
    }

    /// True while a session holds either main inhibitor. Both are taken and
    /// released together, so this only disagrees with itself if that breaks.
    fn is_active(&self) -> bool {
        self.inhibit_fd.is_some() || self.screensaver_inhibit.is_some()
    }

    /// Starts or retargets a session, returning `false` if it could not start.
    ///
    /// Two inhibitors are taken together:
    /// * logind `idle:sleep` blocks suspend from any source and is the only one
    ///   that works outside COSMIC, so failing to get it aborts the session.
    /// * `org.freedesktop.ScreenSaver` is what cosmic-idle obeys. Other desktops
    ///   may lack it and a logind-only session is still useful, so failing to
    ///   get it only leaves a warning.
    fn enable(&mut self, choice: CaffeineDuration) -> bool {
        if !self.is_active() {
            match acquire_inhibit() {
                Ok(fd) => {
                    self.inhibit_fd = Some(fd);
                    self.inhibit_error = None;
                }
                Err(err) => {
                    eprintln!("Failed to acquire inhibit lock (is logind/elogind running?): {err}");
                    self.inhibit_error = Some(fl!("error-start-session", error = err.to_string()));
                    return false;
                }
            }
            self.finish_screensaver_inhibit(acquire_screensaver_inhibit());
        }
        self.active_choice = Some(choice);
        self.deadline = choice.duration().map(|duration| Instant::now() + duration);
        true
    }

    fn finish_screensaver_inhibit(&mut self, result: zbus::Result<ScreenSaverInhibit>) {
        match result {
            Ok(inhibit) => {
                self.screensaver_inhibit = Some(inhibit);
                self.inhibit_error = None;
            }
            Err(err) => {
                eprintln!("Failed to inhibit the screensaver (is cosmic-idle running?): {err}");
                self.inhibit_error = Some(fl!("error-screensaver", error = err.to_string()));
            }
        }
    }

    /// Ends the session. Dropping `screensaver_inhibit` sends `UnInhibit`.
    fn disable(&mut self) {
        self.inhibit_fd = None;
        self.screensaver_inhibit = None;
        self.inhibit_error = None;
        self.active_choice = None;
        self.deadline = None;
    }

    fn finish_lid_inhibit(&mut self, result: zbus::Result<OwnedFd>) {
        match result {
            Ok(fd) => {
                self.lid_inhibit_fd = Some(fd);
                self.lid_inhibit_error = None;
            }
            Err(err) => {
                let error = err.to_string();
                eprintln!("Failed to keep the system awake with lid closed: {error}");
                self.lid_inhibit_error = Some(error);
            }
        }
    }

    fn release_lid_inhibit(&mut self) {
        self.lid_inhibit_fd = None;
        self.lid_inhibit_error = None;
    }

    fn menu_content(&self) -> Element<'_, Message> {
        let Spacing {
            space_none,
            space_xxs,
            space_s,
            ..
        } = cosmic::theme::spacing();

        // One inner `Vec` per group. Empty groups are dropped and a single
        // divider goes between each surviving pair, so a leading, trailing or
        // doubled divider cannot happen whichever sections are present.
        let mut sections: Vec<Vec<Element<'_, Message>>> = Vec::with_capacity(4);

        let now = Instant::now();
        sections.push(
            self.choices()
                .into_iter()
                .map(|choice| self.choice_row(choice, now))
                .collect(),
        );

        // Same geometry as the duration rows, so it needs its own section to
        // not read as one more duration.
        if self.is_active() {
            sections.push(vec![cosmic::applet::menu_button(text::body(fl!(
                "end-session"
            )))
            .on_press(Message::Disable)
            .into()]);
        }

        // A persistent toggle rather than a one-shot action; the divider
        // signals that it behaves differently from the buttons above.
        if self.settings.dangerous_enable_closed_lid_control {
            sections.push(vec![cosmic::applet::padded_control(settings::item(
                fl!("lid-control"),
                toggler(self.lid_inhibit_fd.is_some()).on_toggle(Message::ToggleLidInhibit),
            ))
            .into()]);
        }

        sections.push(self.error_rows());

        let mut list = Column::new().padding([space_xxs, space_none]);
        // Filter before enumerating, so an empty first section cannot take
        // index 0 and let a leading divider through.
        for (index, section) in sections
            .into_iter()
            .filter(|section| !section.is_empty())
            .enumerate()
        {
            if index > 0 {
                list = list.push(
                    cosmic::applet::padded_control(divider::horizontal::default())
                        .padding([space_xxs, space_s]),
                );
            }
            list = list.extend(section);
        }
        list.into()
    }

    fn choice_row(&self, choice: CaffeineDuration, now: Instant) -> Element<'_, Message> {
        let selected = self.active_choice == Some(choice);
        // `ListItem` with zero radii matches `AppletMenu`'s `radius_0`, so the
        // selected row keeps the same shape as the others.
        let class = if selected {
            cosmic::theme::Button::ListItem([0.0; 4])
        } else {
            cosmic::theme::Button::AppletMenu
        };
        cosmic::applet::menu_button(text::body(self.choice_label(choice, now)))
            .class(class)
            .selected(selected)
            .on_press(Message::Enable(choice))
            .into()
    }

    /// Kept in one section so simultaneous errors are not split by a divider.
    fn error_rows(&self) -> Vec<Element<'_, Message>> {
        let lid_error = self
            .lid_inhibit_error
            .as_deref()
            .filter(|_| self.settings.dangerous_enable_closed_lid_control)
            .map(|error| error_row(fl!("error-lid-control", error = error)));
        [
            self.inhibit_error.as_deref().map(error_row),
            lid_error,
            self.config_error.as_deref().map(error_row),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

#[cfg(test)]
#[path = "../tests/unit/window.rs"]
mod tests;
