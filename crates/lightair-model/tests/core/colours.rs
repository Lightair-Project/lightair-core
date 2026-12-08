//! Colours are kept as "#RRGGBB(AA)"; OBS's 0xAABBGGRR numbers (older workspaces, OBS tools)
//! are still read.

use lightair_model::{Colour, Command, Effect, Source, Workspace};
use serde_json::json;

#[test]
fn a_colour_reads_back_as_the_hex_it_was_written_in() {
    for hex in ["#336699", "#33669980", "#00000000"] {
        let c: Colour = serde_json::from_value(json!(hex)).unwrap();
        assert_eq!(serde_json::to_value(c).unwrap(), json!(hex));
    }
    // any case in, upper case out; opaque is written without its alpha
    assert_eq!(Colour::parse("#ff8000ff").map(Colour::hex).as_deref(), Some("#FF8000"));
}

#[test]
fn an_old_obs_number_reads_as_the_same_colour() {
    // 0xAABBGGRR: half see-through #336699
    let c: Colour = serde_json::from_value(json!(0x80996633u32)).unwrap();
    assert_eq!(c.hex(), "#33669980");
    assert_eq!(Colour::of(&json!(0xFF996633u32)), Colour::parse("#336699"));
}

#[test]
fn what_isnt_a_colour_is_refused() {
    for bad in ["336699", "#12345", "#GG0000", "#3366998", ""] {
        assert_eq!(Colour::parse(bad), None, "{bad}");
    }
    assert!(serde_json::from_value::<Colour>(json!(-1)).is_err());
    assert!(serde_json::from_value::<Colour>(json!(0x1_0000_0000u64)).is_err());
}

#[test]
fn commands_keep_colours_as_hex_however_they_were_given() {
    let mut ws = Workspace::new("Show");
    let text = Source::new(
        "Title",
        "text_ft2_source_v2",
        json!({"text": "Hi", "color1": 0xFF996633u32, "color2": "#336699", "outline_color": "#ff000080"}),
    );
    let id = text.id;
    Command::AddSource { source: text }.apply(&mut ws).unwrap();
    assert_eq!(
        ws.sources[&id].settings,
        json!({"text": "Hi", "color1": "#336699", "color2": "#336699", "outline_color": "#FF000080"})
    );

    // a number that isn't a colour setting stays a number
    let layer = Source::new("Fill", "color_source_v3", json!({"color": 0xFF0000FFu32, "width": 64}));
    let fill = layer.id;
    Command::AddSource { source: layer }.apply(&mut ws).unwrap();
    assert_eq!(ws.sources[&fill].settings, json!({"color": "#FF0000", "width": 64}));
    Command::SetSourceSettings { source: fill, settings: json!({"color": 0x8000FF00u32, "width": 32}) }
        .apply(&mut ws)
        .unwrap();
    assert_eq!(ws.sources[&fill].settings, json!({"color": "#00FF0080", "width": 32}));

    // an effect's colour controls, from the catalog
    let mono = Effect::new("Mono", "fx.mono", json!({"tint_color": 0xFF996633u32, "tint": 0.5}));
    let effect = mono.id;
    Command::AddSourceEffect { source: fill, effect: mono, index: None }.apply(&mut ws).unwrap();
    assert_eq!(ws.sources[&fill].effects[0].settings, json!({"tint_color": "#336699", "tint": 0.5}));
    Command::SetSourceEffectSettings { source: fill, effect, settings: json!({"tint_color": 0xFF0000FFu32}) }
        .apply(&mut ws)
        .unwrap();
    assert_eq!(ws.sources[&fill].effects[0].settings, json!({"tint_color": "#FF0000"}));
}
