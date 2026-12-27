//! "Mark as private": Steam's own per-account list of private games. Steam
//! hides those from friends whichever client reports them as playing.
//!
//! Until Steam has a game on that list, Aurora keeps it out of its own
//! reports, and doesn't start it through Steam (which reports by itself).

use model::AppId;
use net::{Connection, Error};
use proto::webui::*;
use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex};

static WANTED: LazyLock<Mutex<BTreeSet<AppId>>> = LazyLock::new(Default::default);

/// Games marked private in Aurora that Steam hasn't confirmed yet.
pub fn set_private_apps(apps: BTreeSet<AppId>) {
    *WANTED.lock().unwrap_or_else(|e| e.into_inner()) = apps;
}

pub(crate) fn wanted() -> BTreeSet<AppId> {
    WANTED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What Steam answered, for the session loop.
pub(crate) struct Update {
    pub generation: u64,
    /// The account's private games, if Steam sent them.
    pub list: Option<BTreeSet<AppId>>,
    /// The change this answers: (game, private).
    pub change: Option<(AppId, bool)>,
    /// The first list after signing in: send what's still unconfirmed.
    pub signed_in: bool,
}

pub(crate) fn app_list(list: Option<&CAccountPrivateAppList>) -> BTreeSet<AppId> {
    list.map(|l| l.appids.iter().map(|&id| id as AppId).collect()).unwrap_or_default()
}

pub(crate) async fn list(conn: &Connection) -> Result<BTreeSet<AppId>, Error> {
    let r: CAccountPrivateAppsGetPrivateAppListResponse = conn.call("AccountPrivateApps.GetPrivateAppList#1", &CAccountPrivateAppsGetPrivateAppListRequest {}).await?;
    Ok(app_list(r.private_apps.as_ref()))
}

/// Change one game, then read Steam's list back: only that says it worked.
pub(crate) async fn set(conn: &Connection, app_id: AppId, private: bool) -> Result<BTreeSet<AppId>, Error> {
    let req = CAccountPrivateAppsToggleAppPrivacyRequest { appids: vec![app_id as i32], private: Some(private) };
    conn.call::<_, CAccountPrivateAppsToggleAppPrivacyResponse>("AccountPrivateApps.ToggleAppPrivacy#1", &req).await?;
    list(conn).await
}
