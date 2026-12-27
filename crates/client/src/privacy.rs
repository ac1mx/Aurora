//! "Mark as private": Steam's own per-account list of private games. Steam
//! hides those from friends whichever client reports them as playing.
//!
//! Until Steam has a game on that list, Aurora keeps it out of its own
//! reports, and doesn't start it through Steam (which reports by itself).

use model::{AppId, SteamId};
use net::{Connection, Error};
use proto::webui::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex};

/// One account's games marked private in Aurora, but not on Steam's list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivateMarks {
    /// To be put on Steam's list: Steam hasn't confirmed them yet.
    pub waiting: BTreeSet<AppId>,
    /// Marked in rc15 or older, which only promised to hide "now playing".
    /// Never sent to Steam unless the player uses the switch again.
    pub local: BTreeSet<AppId>,
}

static MARKS: LazyLock<Mutex<BTreeMap<SteamId, PrivateMarks>>> = LazyLock::new(Default::default);

/// Every account's marks, so a sign-in only ever finds its own.
pub fn set_private_marks(marks: BTreeMap<SteamId, PrivateMarks>) {
    *MARKS.lock().unwrap_or_else(|e| e.into_inner()) = marks;
}

pub(crate) fn marks(account: SteamId) -> PrivateMarks {
    MARKS.lock().unwrap_or_else(|e| e.into_inner()).get(&account).cloned().unwrap_or_default()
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
