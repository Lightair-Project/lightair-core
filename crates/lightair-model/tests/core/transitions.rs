//! Live's scene transitions as a workspace saves them: the shared catalogue's alongside Live's
//! own, and a kind a reader doesn't know still opening.

use lightair_model::{TransitionKind, TransitionLook};

#[test]
fn a_catalogue_transition_is_saved_and_read_back_as_itself() {
    for kind in [
        TransitionKind::Fade,
        TransitionKind::Look(TransitionLook::Iris),
        TransitionKind::Look(TransitionLook::PageCurl),
    ] {
        let saved = serde_json::to_string(&kind).unwrap();
        assert_eq!(serde_json::from_str::<TransitionKind>(&saved).unwrap(), kind, "{saved}");
    }
}

#[test]
fn a_transition_this_version_does_not_know_still_opens() {
    let read = |json: &str| serde_json::from_str::<TransitionKind>(json).unwrap();
    assert_eq!(read(r#""Teleport""#), TransitionKind::Fade, "an unknown kind of Live's reads as a fade");
    assert_eq!(
        read(r#"{"Look":"teleport"}"#),
        TransitionKind::Look(TransitionLook::Crossfade),
        "an unknown look as a crossfade"
    );
    assert_eq!(read("42"), TransitionKind::Fade, "and anything else as a fade");
}

#[test]
fn live_offers_no_transition_it_cannot_play_between_two_scenes() {
    let offered: Vec<TransitionKind> = TransitionKind::looks().collect();
    assert!(offered.contains(&TransitionKind::Look(TransitionLook::Iris)), "the catalogue is offered");
    for k in offered {
        let TransitionKind::Look(l) = k else { panic!("{k:?} is one of Live's own") };
        // a scene change has no medium of the transition's own, no frames either side of a jump
        // and no recording's pointer
        assert!(!l.needs_source(), "{l:?} needs a medium");
        assert!(!matches!(l, TransitionLook::MorphCut | TransitionLook::SmartZoom), "{l:?}");
    }
}
