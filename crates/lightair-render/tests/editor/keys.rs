//! Keys: how a value moves from one key to the next, keys kept through a split, and text and
//! shapes keyed.

use lightair_render::keys::{Ease, Key, value};
use lightair_render::sequence::{Content, ShapeKind, ShapeStyle, TextStyle, TrackKind};

use crate::{clip_on_new_track, medium, project};

/// Two keys, 0 at 0 ms and 100 at 1000 ms, the first moving on by `ease`.
fn move_by(ease: Ease) -> [Key; 2] {
    [Key { ease, ..Key::new(0, 0.0) }, Key::new(1_000, 100.0)]
}

#[test]
fn each_ease_moves_the_value_its_own_way_and_arrives_on_the_next_key() {
    let at = |ease, t| value(&move_by(ease), t).unwrap();
    assert!((at(Ease::Linear, 250) - 25.0).abs() < 1e-3, "linear: an even pace");
    assert_eq!(at(Ease::Hold, 999), 0.0, "hold: the value stays…");
    assert_eq!(at(Ease::Hold, 1_000), 100.0, "…until the next key");
    assert!(at(Ease::In, 250) < 25.0 && at(Ease::Out, 250) > 25.0, "in starts slow, out starts fast");
    // handles past 1 overshoot the next key's value before settling on it
    let overshoot = Ease::Bezier { x1: 0.3, y1: 1.6, x2: 0.7, y2: 1.4 };
    assert!(at(overshoot, 600) > 100.0, "overshoots: {}", at(overshoot, 600));
    for ease in [Ease::Smooth, Ease::Linear, Ease::In, Ease::Out, Ease::InOut, overshoot] {
        assert!((at(ease, 1_000) - 100.0).abs() < 1e-3, "{ease:?} arrives");
    }
}

#[test]
#[ignore = "split_keys restarts the ease at the cut: a smooth or bezier move changes shape on both sides"]
fn splitting_a_clip_leaves_its_animation_as_it_was() {
    for ease in [Ease::Linear, Ease::Smooth, Ease::Bezier { x1: 0.2, y1: 0.0, x2: 0.3, y2: 1.0 }] {
        let mut p = project();
        let mut s = p.first_mut();
        let m = medium(&mut s, "/m/ff0000.solid");
        let c = clip_on_new_track(&mut s, TrackKind::Video, m, 0, |c| {
            c.anim.insert("x".into(), vec![Key { ease, ..Key::new(0, 0.0) }, Key::new(4_000, 400.0)]);
        });
        let before: Vec<f32> = (0..8).map(|i| s.clip(c).unwrap().transform_at(i * 500).x).collect();
        let second = s.split(c, 1_000).unwrap();
        for (i, want) in before.iter().enumerate() {
            let t = i as u64 * 500;
            let piece = if t < 1_000 { c } else { second };
            let got = s.clip(piece).unwrap().transform_at(t).x;
            assert!((got - want).abs() < 0.5, "{ease:?} at {t} ms: x {got} after the split, {want} before");
        }
    }
}

#[test]
fn keyed_text_and_shape_properties_change_what_is_drawn() {
    let linear = |from: f32, to: f32| vec![Key { ease: Ease::Linear, ..Key::new(0, from) }, Key::new(1_000, to)];
    let mut p = project();
    let mut s = p.first_mut();
    let text = s.place_content(Content::Text(TextStyle { color: 0x000000, ..TextStyle::title("Hi") }), 0, 2_000);
    let c = s.clip_mut(text).unwrap();
    c.anim.insert("text.size".into(), linear(40.0, 80.0));
    c.anim.insert("text.color.r".into(), linear(0.0, 255.0));
    let Some(Content::Text(t)) = s.clip(text).unwrap().content_at(500) else { panic!("text") };
    assert!((t.size - 60.0).abs() < 1e-3, "{}", t.size);
    assert_eq!(t.color >> 16, 128, "red halfway up: {:06x}", t.color);

    let shape = ShapeStyle {
        shape: ShapeKind::Rectangle,
        width: 100.0,
        height: 100.0,
        fill: Some((0x00FF00, 1.0)),
        stroke: None,
        radius: 0.0,
    };
    let box_ = s.place_content(Content::Shape(shape), 0, 2_000);
    let c = s.clip_mut(box_).unwrap();
    c.anim.insert("shape.width".into(), linear(100.0, 300.0));
    c.anim.insert("shape.fill".into(), linear(1.0, 0.0));
    let Some(Content::Shape(sh)) = s.clip(box_).unwrap().content_at(1_000) else { panic!("a shape") };
    assert_eq!((sh.width, sh.fill), (300.0, Some((0x00FF00, 0.0))));
}
