use super::*;

#[test]
fn repeated_enter_cannot_accept_a_confirmation() {
    let key = KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
    assert!(key_input(key, Page::Overview, false).is_none());
    assert!(matches!(
        key_input(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Page::Overview,
            false
        ),
        Some(Input::Enter)
    ));
}

#[test]
fn control_c_and_back_tab_map_to_quit_and_previous_page() {
    assert!(matches!(
        key_input(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Page::Overview,
            false
        ),
        Some(Input::Quit)
    ));
    assert!(matches!(
        key_input(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            Page::Overview,
            false
        ),
        Some(Input::Visit(Page::More))
    ));
}

#[test]
fn typing_q_and_r_in_an_input_field_does_not_quit_or_refresh() {
    for character in ['q', 'R', '1', '5', 'V'] {
        let key = KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE);
        assert!(
            matches!(key_input(key, Page::More, true), Some(Input::Character(typed)) if typed == character)
        );
    }
    let key = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
    assert!(matches!(
        key_input(key, Page::More, true),
        Some(Input::DeletePrevious)
    ));
}
