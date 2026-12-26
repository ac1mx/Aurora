//! Convert a successful CM license list into the signed-in account's active
//! package grants. Family library access is resolved separately by account.rs.

use crate::Error;
use proto::CMsgClientLicenseList;
use std::collections::BTreeMap;

// CM package flags, not the distinct Steamworks app-ownership flags.
// https://github.com/SteamRE/SteamKit/blob/master/Resources/SteamLanguage/enums.steamd
const PENDING: u32 = 0x4;
const EXPIRED: u32 = 0x8;
const CANCELLED_BY_USER: u32 = 0x10;
const CANCELLED_BY_ADMIN: u32 = 0x20;
// 0x200 is deliberately not ineligible: Steam sets it on active free-to-play
// grants (a Marvel Rivals license arrives as type 1, flags 0x200).
#[cfg(test)]
const REGION_FLAG: u32 = 0x200;
const CANCELLED_BY_FRAUD_LOCK: u32 = 0x400;
const NOT_ACTIVATED: u32 = 0x800;
const BORROWED: u32 = 0x4000;
const CANCELLED_BY_PARTNER: u32 = 0x40000;
const NO_LICENSE: u32 = 0;

const INELIGIBLE_FLAGS: u32 = PENDING
    | EXPIRED
    | CANCELLED_BY_USER
    | CANCELLED_BY_ADMIN
    | CANCELLED_BY_FRAUD_LOCK
    | NOT_ACTIVATED
    | BORROWED
    | CANCELLED_BY_PARTNER;

pub(crate) fn owned_packages(list: CMsgClientLicenseList, me: model::SteamId) -> Result<Vec<(u32, u64)>, Error> {
    if list.eresult() != net::eresult::OK {
        return Err(net::Error::EResult(list.eresult(), "Steam rejected the license list".into()).into());
    }
    let account = model::steam_id_to_account(me);
    let mut packages = BTreeMap::new();
    let raw = list.licenses.len();
    for license in &list.licenses {
        let foreign = license.owner_id.is_some_and(|owner| owner != 0 && owner != account);
        if foreign || license.license_type == Some(NO_LICENSE) || license.flags() & INELIGIBLE_FLAGS != 0 {
            tracing::info!(
                "license list: dropped package {:?} (owner {:?}, type {:?}, flags {:#x})",
                license.package_id, license.owner_id, license.license_type, license.flags()
            );
        } else if license.flags() & 0x200 != 0 {
            tracing::info!(
                "license list: kept package {:?} flagged 0x200 (type {:?}, flags {:#x})",
                license.package_id, license.license_type, license.flags()
            );
        }
    }
    tracing::info!("license list: {raw} from Steam for account {account}");
    for license in list.licenses {
        // Zero is a real Steam package (legacy free-to-play); an absent
        // package_id is not. Omitted/zero owner IDs are account-wide grants
        // when the CM gives no other owner. Explicitly foreign owners never
        // confer this account's ownership, even without the Borrowed flag.
        let Some(package_id) = license.package_id else { continue };
        if license.owner_id.is_some_and(|owner| owner != 0 && owner != account) {
            continue;
        }
        if license.license_type == Some(NO_LICENSE) || license.flags() & INELIGIBLE_FLAGS != 0 {
            continue;
        }
        // A failed renewal alone is not proof the current term expired.
        // Likewise a time-limited/free grant remains valid until Steam marks
        // it inactive. A zero token simply means no access token was supplied.
        let token = license.access_token();
        let stored = packages.entry(package_id).or_insert(token);
        if *stored == 0 {
            *stored = token;
        }
    }
    Ok(packages.into_iter().collect())
}

/// When the signed-in account acquired each package it owns: the newest
/// creation time among the licenses [`owned_packages`] keeps, in Unix seconds.
/// Steam sends zero for some licenses; those packages get no time.
pub(crate) fn acquisition_times(list: &CMsgClientLicenseList, me: model::SteamId) -> BTreeMap<u32, u64> {
    let account = model::steam_id_to_account(me);
    let mut times = BTreeMap::new();
    for license in &list.licenses {
        let Some(package_id) = license.package_id else { continue };
        if license.owner_id.is_some_and(|owner| owner != 0 && owner != account)
            || license.license_type == Some(NO_LICENSE)
            || license.flags() & INELIGIBLE_FLAGS != 0
        {
            continue;
        }
        let created = u64::from(license.time_created());
        if created == 0 {
            continue;
        }
        times.entry(package_id).and_modify(|t: &mut u64| *t = (*t).max(created)).or_insert(created);
    }
    times
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::c_msg_client_license_list::License;

    const ME: model::SteamId = model::account_to_steam_id(42);

    fn license(id: u32, owner: Option<u32>, flags: u32) -> License {
        License { package_id: Some(id), owner_id: owner, flags: Some(flags), ..Default::default() }
    }

    fn list(licenses: Vec<License>) -> CMsgClientLicenseList {
        CMsgClientLicenseList { eresult: Some(net::eresult::OK), licenses }
    }

    #[test]
    fn rejects_foreign_borrowed_and_inactive_grants_without_losing_a_valid_copy() {
        let mut licenses = vec![
            license(1, Some(42), 0),
            license(1, Some(17), BORROWED),
            license(2, Some(17), 0),
            license(3, Some(42), BORROWED),
        ];
        for (i, flag) in [PENDING, EXPIRED, CANCELLED_BY_USER, CANCELLED_BY_ADMIN,
            CANCELLED_BY_FRAUD_LOCK, NOT_ACTIVATED,
            CANCELLED_BY_PARTNER].into_iter().enumerate()
        {
            licenses.push(license(10 + i as u32, None, flag | 0x40));
        }
        assert_eq!(owned_packages(list(licenses), ME).unwrap(), [(1, 0)]);
    }

    #[test]
    fn accepts_legacy_free_and_active_limited_grants_but_not_absent_package_or_no_license() {
        let licenses = vec![
            License::default(),
            license(0, Some(0), 0),
            License { license_type: Some(NO_LICENSE), ..license(4, Some(42), 0) },
            License { access_token: Some(99), license_type: Some(2), ..license(5, None, 0x80000) },
            license(5, Some(42), 0),
            license(6, Some(42), 0x2),
            license(7, None, 0),
            License { license_type: Some(1), ..license(8, Some(42), REGION_FLAG) },
        ];
        assert_eq!(owned_packages(list(licenses), ME).unwrap(), [(0, 0), (5, 99), (6, 0), (7, 0), (8, 0)]);
    }

    #[test]
    fn acquisition_times_come_from_kept_licenses_only() {
        let at = |l: License, t: u32| License { time_created: Some(t), ..l };
        let licenses = vec![
            at(license(1, Some(42), 0), 100),
            at(license(1, Some(42), 0), 300),
            at(license(1, Some(17), 0), 900),
            at(license(2, Some(42), EXPIRED), 500),
            at(license(3, None, 0), 0),
            at(license(4, None, 0), 200),
        ];
        let times = acquisition_times(&list(licenses), ME);
        assert_eq!(times, BTreeMap::from([(1, 300), (4, 200)]));
    }

    #[test]
    fn distinguishes_successful_empty_from_failed_reply() {
        assert!(owned_packages(list(vec![]), ME).unwrap().is_empty());
        assert!(owned_packages(CMsgClientLicenseList::default(), ME).is_err());
    }
}
