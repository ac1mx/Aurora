//! When game updates may start and which download goes next: the update
//! schedule, the per-game choices and "Allow downloads while playing".
//! Only decisions live here; the session acts on them.

use model::AppId;
use std::collections::BTreeSet;

/// The player's choices, as the app last sent them ([`crate::Command::DownloadPolicy`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadPolicy {
    /// "Automatic updates".
    pub auto_updates: bool,
    /// "Only auto-update games between": local hours, `None` = any time.
    pub window: Option<(u8, u8)>,
    /// "Allow downloads while playing".
    pub while_playing: bool,
    /// Games whose "Background downloads" is "Always allow".
    pub allow: BTreeSet<AppId>,
    /// Games whose "Background downloads" is "Never allow".
    pub never: BTreeSet<AppId>,
    /// "Only update when I launch it".
    pub on_launch: BTreeSet<AppId>,
    /// "High priority: update before other games".
    pub high_priority: BTreeSet<AppId>,
}

impl DownloadPolicy {
    /// Is it the time of day automatic updates may start?
    pub fn window_open(&self, hour: u8) -> bool {
        self.window.is_none_or(|(from, to)| in_window(from, to, hour))
    }

    /// May this game's update start by itself at `hour`?
    pub fn may_auto_update(&self, app: AppId, hour: u8) -> bool {
        self.auto_updates && !self.on_launch.contains(&app) && self.window_open(hour)
    }

    /// Does this game's download wait while a game runs? `itself`: it is the
    /// game being played, whose files must not change under it.
    pub fn waits_for_game(&self, app: AppId, itself: bool) -> bool {
        itself || self.never.contains(&app) || !(self.while_playing || self.allow.contains(&app))
    }

    /// Where a new download joins the queue. A high priority game goes before
    /// the first one that isn't; everyone else goes last. Games already
    /// queued keep the order the player gave them.
    pub fn queue_position(&self, queue: impl ExactSizeIterator<Item = AppId>, app: AppId) -> usize {
        let len = queue.len();
        if !self.high_priority.contains(&app) {
            return len;
        }
        let mut queue = queue;
        queue.position(|id| !self.high_priority.contains(&id)).unwrap_or(len)
    }
}

/// Is `hour` within `from`:00 (included) to `to`:00 (excluded)? The window may
/// cross midnight. The same hour twice means the whole day, not never.
pub fn in_window(from: u8, to: u8, hour: u8) -> bool {
    match from.cmp(&to) {
        std::cmp::Ordering::Less => (from..to).contains(&hour),
        std::cmp::Ordering::Equal => true,
        std::cmp::Ordering::Greater => hour >= from || hour < to,
    }
}

/// The local time's hour (0-23).
pub fn local_hour() -> u8 {
    #[cfg(windows)]
    {
        let mut st = unsafe { std::mem::zeroed::<windows_sys::Win32::Foundation::SYSTEMTIME>() };
        unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut st) };
        st.wHour.min(23) as u8
    }
    #[cfg(unix)]
    {
        let now = unsafe { libc::time(std::ptr::null_mut()) };
        let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
        unsafe { libc::localtime_r(&now, &mut tm) };
        tm.tm_hour.clamp(0, 23) as u8
    }
}

/// What the session keeps to follow the policy.
#[derive(Default)]
pub(crate) struct Gate {
    /// Nothing starts by itself until the app has sent it.
    pub policy: Option<DownloadPolicy>,
    /// The window as last reported ([`crate::Event::UpdateWindow`]).
    pub window_open: bool,
    /// Queued by the app rather than the player, and not started yet.
    pub auto: BTreeSet<AppId>,
    /// Started by the player while a game runs: these don't wait for it.
    pub forced: BTreeSet<AppId>,
    /// The running download was paused because a game runs.
    pub paused_for_game: bool,
    /// The download the player waits for: the running one makes way for it.
    pub first: Option<AppId>,
    /// Paused by the player when they made way: they come back paused.
    pub keep_paused: BTreeSet<AppId>,
}

impl Gate {
    pub fn may_auto_update(&self, app: AppId, hour: u8) -> bool {
        self.policy.as_ref().is_some_and(|p| p.may_auto_update(app, hour))
    }

    /// Must this download wait for the game being played?
    pub fn holds(&self, app: AppId, playing: bool, itself: bool) -> bool {
        playing && !self.forced.contains(&app) && self.policy.as_ref().is_some_and(|p| p.waits_for_game(app, itself))
    }

    pub fn queue_position(&self, queue: impl ExactSizeIterator<Item = AppId>, app: AppId) -> usize {
        let len = queue.len();
        self.policy.as_ref().map_or(len, |p| p.queue_position(queue, app))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_hours(from: u8, to: u8) -> Vec<u8> {
        (0..24).filter(|h| in_window(from, to, *h)).collect()
    }

    #[test]
    fn window_within_a_day() {
        assert_eq!(open_hours(1, 7), [1, 2, 3, 4, 5, 6]);
        assert_eq!(open_hours(0, 1), [0]);
        assert_eq!(open_hours(22, 23), [22]);
        assert_eq!(open_hours(0, 23), (0..23).collect::<Vec<_>>());
    }

    #[test]
    fn window_across_midnight() {
        assert_eq!(open_hours(22, 6), [0, 1, 2, 3, 4, 5, 22, 23]);
        assert_eq!(open_hours(23, 0), [23]);
        assert_eq!(open_hours(7, 6), (0..24).filter(|h| *h != 6).collect::<Vec<_>>());
    }

    #[test]
    fn the_same_hour_twice_is_the_whole_day() {
        for h in 0..24 {
            assert_eq!(open_hours(h, h).len(), 24);
        }
    }

    #[test]
    fn automatic_updates_need_the_switch_the_game_and_the_hour() {
        let mut p = DownloadPolicy { auto_updates: true, window: Some((1, 7)), on_launch: [2].into(), high_priority: [3].into(), ..Default::default() };
        assert!(p.may_auto_update(1, 1));
        assert!(!p.may_auto_update(1, 7));
        assert!(!p.may_auto_update(2, 1), "only when launched");
        // High priority is about the order, not the hours.
        assert!(p.may_auto_update(3, 6) && !p.may_auto_update(3, 12));
        p.window = None;
        assert!(p.may_auto_update(1, 12));
        p.auto_updates = false;
        assert!(!p.may_auto_update(1, 12));
        assert!(!Gate::default().may_auto_update(1, 1), "nothing before the settings are known");
    }

    #[test]
    fn background_choice_overrides_the_global_one() {
        let mut p = DownloadPolicy { allow: [1].into(), never: [2].into(), ..Default::default() };
        for global in [false, true] {
            p.while_playing = global;
            assert!(!p.waits_for_game(1, false));
            assert!(p.waits_for_game(2, false));
            assert_eq!(p.waits_for_game(3, false), !global);
            assert!(p.waits_for_game(1, true), "never the game being played");
        }
        let mut gate = Gate { policy: Some(p), ..Default::default() };
        assert!(!gate.holds(2, false, false), "nothing waits when no game runs");
        assert!(gate.holds(2, true, false));
        gate.forced.insert(2);
        assert!(!gate.holds(2, true, false), "the player started it");
    }

    #[test]
    fn high_priority_goes_first_and_keeps_the_players_order() {
        let p = DownloadPolicy { high_priority: [8, 9].into(), ..Default::default() };
        let at = |queue: &[AppId], app| p.queue_position(queue.iter().copied(), app);
        assert_eq!(at(&[], 9), 0);
        assert_eq!(at(&[3, 1, 2], 4), 3);
        assert_eq!(at(&[3, 1, 2], 9), 0);
        assert_eq!(at(&[8, 3, 1], 9), 1, "after the ones already first");
        assert_eq!(at(&[3, 8, 1], 9), 0, "8 stays where the player dragged it");
        assert_eq!(at(&[8], 9), 1);
    }
}
