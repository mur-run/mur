use super::{CHANNEL_LOOKUP_LIMIT, ChannelRef, RECENT_LIMIT, resolve};
use crate::cmd::agent::cli::persist::{self, Session};
use tempfile::TempDir;

#[test]
fn a_channel_pushed_off_the_listing_is_still_reachable_by_its_number() {
    let tmp = TempDir::new().unwrap();
    crate::channel_writer::plant_identity_for(tmp.path(), "qa");
    crate::channel_writer::plant_human_identity(tmp.path());
    // The oldest channel is #1 and will be far off the end of a
    // newest-first listing of RECENT_LIMIT rows.
    for i in 0..(RECENT_LIMIT + 5) {
        let mut s = Session::create(tmp.path(), "qa").unwrap();
        s.append("user", &format!("conversation {i}"), None, &[])
            .unwrap();
    }
    let listed = persist::list_recent(tmp.path(), "qa", RECENT_LIMIT).unwrap();
    assert_eq!(listed.len(), RECENT_LIMIT, "sanity: the listing is capped");
    assert!(
        resolve(&listed, &ChannelRef::Ordinal(1)).is_err(),
        "sanity: #1 is off the listing, which is why the wider window exists"
    );

    let window = persist::list_recent(tmp.path(), "qa", CHANNEL_LOOKUP_LIMIT).unwrap();
    assert_eq!(
        resolve(&window, &ChannelRef::Ordinal(1))
            .expect("#1 must still resolve")
            .ordinal,
        1
    );
}

/// #3167: the lookup is not a window. With room for a single row, the oldest
/// channel is still found, because only channels the number names are counted.
#[test]
fn a_number_resolves_however_many_newer_channels_there_are() {
    let tmp = TempDir::new().unwrap();
    crate::channel_writer::plant_identity_for(tmp.path(), "qa");
    crate::channel_writer::plant_human_identity(tmp.path());
    for i in 0..3 {
        let mut s = Session::create(tmp.path(), "qa").unwrap();
        s.append("user", &format!("conversation {i}"), None, &[])
            .unwrap();
    }
    let target = ChannelRef::Ordinal(1);
    let newest = persist::list_recent(tmp.path(), "qa", 1).unwrap();
    assert!(
        resolve(&newest, &target).is_err(),
        "sanity: #1 is not the newest"
    );

    let found = persist::find(
        tmp.path(),
        "qa",
        1,
        mur_channel::purpose::is_conversation_with,
        |id, n| super::channel_listing::may_name(&target, id, n),
    )
    .unwrap();
    assert_eq!(resolve(&found, &target).unwrap().ordinal, 1);
}
