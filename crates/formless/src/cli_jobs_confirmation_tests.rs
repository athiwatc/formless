use super::confirm_schedule_preview;
use serde_json::json;
use std::io::Cursor;

fn preview() -> serde_json::Value {
    json!({
        "cron":"0 9 * * 1-5",
        "assumptions":["weekly defaults to Monday"],
        "next":[]
    })
}

#[test]
fn eof_requires_explicit_noninteractive_confirmation() {
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut output = Vec::new();
    let error =
        confirm_schedule_preview("weekly", &preview(), false, &mut input, &mut output).unwrap_err();
    assert!(error.to_string().contains("--yes"), "{error}");
}

#[test]
fn explicit_cancel_and_yes_keep_their_confirmation_behavior() {
    let mut input = Cursor::new(b"n\n".to_vec());
    let mut output = Vec::new();
    assert!(
        !confirm_schedule_preview("weekly", &preview(), false, &mut input, &mut output).unwrap()
    );

    let mut input = Cursor::new(Vec::<u8>::new());
    assert!(confirm_schedule_preview("weekly", &preview(), true, &mut input, &mut output).unwrap());
}
