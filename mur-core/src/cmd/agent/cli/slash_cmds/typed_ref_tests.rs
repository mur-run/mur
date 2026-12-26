//! #3167: every way a channel is shown on screen can be typed back at
//! `/channels`: `#N` as the status bar prints it, and a whole dashed id.

use super::{ChannelRef, ResolveErr, SlashCmd, parse_slash, resolve};
use crate::cmd::agent::cli::persist::SessionInfo;

const ID: &str = "01a2ab93-68e3-79a1-8393-a9259b67b9dc";
const DIGIT_ID: &str = "20170000-68e3-79a1-8393-a9259b67b9dc";

fn si(id: &str, ordinal: u64) -> SessionInfo {
    SessionInfo {
        handle: mur_channel::handle::Handles::default().typeable(id),
        id: id.into(),
        preview: String::new(),
        turns: 1,
        ordinal,
    }
}

fn typed(word: &str) -> ChannelRef {
    match parse_slash(&format!("/channels {word}")) {
        Some(SlashCmd::Channels {
            target: Some(t), ..
        }) => t,
        other => panic!("/channels {word} parsed as {other:?}"),
    }
}

#[test]
fn hash_number_is_the_ordinal_even_when_an_id_starts_with_it() {
    let rows = vec![si(DIGIT_ID, 5), si(ID, 2017)];
    assert_eq!(resolve(&rows, &typed("#2017")).unwrap().id, ID);
}

#[test]
fn hash_digits_fall_back_to_an_id_prefix() {
    let rows = vec![si(DIGIT_ID, 5), si(ID, 7)];
    assert_eq!(resolve(&rows, &typed("#2017")).unwrap().id, DIGIT_ID);
}

/// `#99` reads as a number, so an unknown one is "not found", not "too short".
#[test]
fn an_unknown_hash_number_is_not_found() {
    assert_eq!(
        resolve(&[si(ID, 7)], &typed("#99")).unwrap_err(),
        ResolveErr::NotFound
    );
}

/// Ordinals are never printed with a leading zero; ids nearly always have one.
#[test]
fn hash_digits_with_a_leading_zero_are_an_id() {
    let id = "01940123-68e3-79a1-8393-a9259b67b9dc";
    let rows = vec![si(ID, 1_940_123), si(id, 3)];
    assert_eq!(resolve(&rows, &typed("#01940123")).unwrap().id, id);
}

#[test]
fn a_whole_dashed_id_resolves_with_or_without_the_hash() {
    let rows = vec![si(ID, 7)];
    for word in [ID.to_string(), format!("#{ID}"), ID.to_uppercase()] {
        assert_eq!(resolve(&rows, &typed(&word)).unwrap().id, ID, "{word}");
    }
}
