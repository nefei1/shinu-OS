//! Layout translation for normalized keyboard events.
//!
//! Caps Lock affects letters only. Shift selects the shifted symbol layer;
//! for letters, Shift and Caps Lock combine using XOR.

use crate::input_abi::{
    INPUT_MODIFIER_ALT, INPUT_MODIFIER_CAPS_LOCK, INPUT_MODIFIER_SHIFT, InputKeyCode as Key,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyboardLayout {
    Us,
    Russian,
}

fn letter(base: char, shifted: char, modifiers: u8) -> char {
    let uppercase =
        (modifiers & INPUT_MODIFIER_SHIFT != 0) ^ (modifiers & INPUT_MODIFIER_CAPS_LOCK != 0);
    if uppercase { shifted } else { base }
}

/// Converts one normalized key-down event to a Unicode scalar value.
/// Key releases and unsupported keys are intentionally not translated.
pub fn translate(layout: KeyboardLayout, key: Key, modifiers: u8) -> Option<char> {
    let shift = modifiers & INPUT_MODIFIER_SHIFT != 0;
    let value = match key {
        Key::A => letter(
            if layout == KeyboardLayout::Us {
                'a'
            } else {
                'ф'
            },
            if layout == KeyboardLayout::Us {
                'A'
            } else {
                'Ф'
            },
            modifiers,
        ),
        Key::B => letter(
            if layout == KeyboardLayout::Us {
                'b'
            } else {
                'и'
            },
            if layout == KeyboardLayout::Us {
                'B'
            } else {
                'И'
            },
            modifiers,
        ),
        Key::C => letter(
            if layout == KeyboardLayout::Us {
                'c'
            } else {
                'с'
            },
            if layout == KeyboardLayout::Us {
                'C'
            } else {
                'С'
            },
            modifiers,
        ),
        Key::D => letter(
            if layout == KeyboardLayout::Us {
                'd'
            } else {
                'в'
            },
            if layout == KeyboardLayout::Us {
                'D'
            } else {
                'В'
            },
            modifiers,
        ),
        Key::E => letter(
            if layout == KeyboardLayout::Us {
                'e'
            } else {
                'у'
            },
            if layout == KeyboardLayout::Us {
                'E'
            } else {
                'У'
            },
            modifiers,
        ),
        Key::F => letter(
            if layout == KeyboardLayout::Us {
                'f'
            } else {
                'а'
            },
            if layout == KeyboardLayout::Us {
                'F'
            } else {
                'А'
            },
            modifiers,
        ),
        Key::G => letter(
            if layout == KeyboardLayout::Us {
                'g'
            } else {
                'п'
            },
            if layout == KeyboardLayout::Us {
                'G'
            } else {
                'П'
            },
            modifiers,
        ),
        Key::H => letter(
            if layout == KeyboardLayout::Us {
                'h'
            } else {
                'р'
            },
            if layout == KeyboardLayout::Us {
                'H'
            } else {
                'Р'
            },
            modifiers,
        ),
        Key::I => letter(
            if layout == KeyboardLayout::Us {
                'i'
            } else {
                'ш'
            },
            if layout == KeyboardLayout::Us {
                'I'
            } else {
                'Ш'
            },
            modifiers,
        ),
        Key::J => letter(
            if layout == KeyboardLayout::Us {
                'j'
            } else {
                'о'
            },
            if layout == KeyboardLayout::Us {
                'J'
            } else {
                'О'
            },
            modifiers,
        ),
        Key::K => letter(
            if layout == KeyboardLayout::Us {
                'k'
            } else {
                'л'
            },
            if layout == KeyboardLayout::Us {
                'K'
            } else {
                'Л'
            },
            modifiers,
        ),
        Key::L => letter(
            if layout == KeyboardLayout::Us {
                'l'
            } else {
                'д'
            },
            if layout == KeyboardLayout::Us {
                'L'
            } else {
                'Д'
            },
            modifiers,
        ),
        Key::M => letter(
            if layout == KeyboardLayout::Us {
                'm'
            } else {
                'ь'
            },
            if layout == KeyboardLayout::Us {
                'M'
            } else {
                'Ь'
            },
            modifiers,
        ),
        Key::N => letter(
            if layout == KeyboardLayout::Us {
                'n'
            } else {
                'т'
            },
            if layout == KeyboardLayout::Us {
                'N'
            } else {
                'Т'
            },
            modifiers,
        ),
        Key::O => letter(
            if layout == KeyboardLayout::Us {
                'o'
            } else {
                'щ'
            },
            if layout == KeyboardLayout::Us {
                'O'
            } else {
                'Щ'
            },
            modifiers,
        ),
        Key::P => letter(
            if layout == KeyboardLayout::Us {
                'p'
            } else {
                'з'
            },
            if layout == KeyboardLayout::Us {
                'P'
            } else {
                'З'
            },
            modifiers,
        ),
        Key::Q => letter(
            if layout == KeyboardLayout::Us {
                'q'
            } else {
                'й'
            },
            if layout == KeyboardLayout::Us {
                'Q'
            } else {
                'Й'
            },
            modifiers,
        ),
        Key::R => letter(
            if layout == KeyboardLayout::Us {
                'r'
            } else {
                'к'
            },
            if layout == KeyboardLayout::Us {
                'R'
            } else {
                'К'
            },
            modifiers,
        ),
        Key::S => letter(
            if layout == KeyboardLayout::Us {
                's'
            } else {
                'ы'
            },
            if layout == KeyboardLayout::Us {
                'S'
            } else {
                'Ы'
            },
            modifiers,
        ),
        Key::T => letter(
            if layout == KeyboardLayout::Us {
                't'
            } else {
                'е'
            },
            if layout == KeyboardLayout::Us {
                'T'
            } else {
                'Е'
            },
            modifiers,
        ),
        Key::U => letter(
            if layout == KeyboardLayout::Us {
                'u'
            } else {
                'г'
            },
            if layout == KeyboardLayout::Us {
                'U'
            } else {
                'Г'
            },
            modifiers,
        ),
        Key::V => letter(
            if layout == KeyboardLayout::Us {
                'v'
            } else {
                'м'
            },
            if layout == KeyboardLayout::Us {
                'V'
            } else {
                'М'
            },
            modifiers,
        ),
        Key::W => letter(
            if layout == KeyboardLayout::Us {
                'w'
            } else {
                'ц'
            },
            if layout == KeyboardLayout::Us {
                'W'
            } else {
                'Ц'
            },
            modifiers,
        ),
        Key::X => letter(
            if layout == KeyboardLayout::Us {
                'x'
            } else {
                'ч'
            },
            if layout == KeyboardLayout::Us {
                'X'
            } else {
                'Ч'
            },
            modifiers,
        ),
        Key::Y => letter(
            if layout == KeyboardLayout::Us {
                'y'
            } else {
                'н'
            },
            if layout == KeyboardLayout::Us {
                'Y'
            } else {
                'Н'
            },
            modifiers,
        ),
        Key::Z => letter(
            if layout == KeyboardLayout::Us {
                'z'
            } else {
                'я'
            },
            if layout == KeyboardLayout::Us {
                'Z'
            } else {
                'Я'
            },
            modifiers,
        ),
        Key::Digit1 => {
            if shift {
                '!'
            } else {
                '1'
            }
        }
        Key::Digit2 => {
            if shift {
                if layout == KeyboardLayout::Us {
                    '@'
                } else {
                    '"'
                }
            } else {
                '2'
            }
        }
        Key::Digit3 => {
            if shift {
                if layout == KeyboardLayout::Us {
                    '#'
                } else {
                    '№'
                }
            } else {
                '3'
            }
        }
        Key::Digit4 => {
            if shift {
                if layout == KeyboardLayout::Us {
                    '$'
                } else {
                    ';'
                }
            } else {
                '4'
            }
        }
        Key::Digit5 => {
            if shift {
                '%'
            } else {
                '5'
            }
        }
        Key::Digit6 => {
            if shift {
                if layout == KeyboardLayout::Us {
                    '^'
                } else {
                    ':'
                }
            } else {
                '6'
            }
        }
        Key::Digit7 => {
            if shift {
                if layout == KeyboardLayout::Us {
                    '&'
                } else {
                    '?'
                }
            } else {
                '7'
            }
        }
        Key::Digit8 => {
            if shift {
                '*'
            } else {
                '8'
            }
        }
        Key::Digit9 => {
            if shift {
                '('
            } else {
                '9'
            }
        }
        Key::Digit0 => {
            if shift {
                ')'
            } else {
                '0'
            }
        }
        Key::Minus => {
            if shift {
                '_'
            } else {
                '-'
            }
        }
        Key::Equal => {
            if shift {
                '+'
            } else {
                '='
            }
        }
        Key::Space => ' ',
        Key::Tab => '\t',
        Key::Enter | Key::KeypadEnter => '\n',
        Key::Backspace => '\u{8}',
        Key::LeftBracket => {
            if layout == KeyboardLayout::Us {
                if shift { '{' } else { '[' }
            } else {
                letter('х', 'Х', modifiers)
            }
        }
        Key::RightBracket => {
            if layout == KeyboardLayout::Us {
                if shift { '}' } else { ']' }
            } else {
                letter('ъ', 'Ъ', modifiers)
            }
        }
        Key::Semicolon => {
            if layout == KeyboardLayout::Us {
                if shift { ':' } else { ';' }
            } else {
                letter('ж', 'Ж', modifiers)
            }
        }
        Key::Apostrophe => {
            if layout == KeyboardLayout::Us {
                if shift { '"' } else { '\'' }
            } else {
                letter('э', 'Э', modifiers)
            }
        }
        Key::Grave => {
            if layout == KeyboardLayout::Us {
                if shift { '~' } else { '`' }
            } else {
                letter('ё', 'Ё', modifiers)
            }
        }
        Key::Backslash => {
            if layout == KeyboardLayout::Us {
                if shift { '|' } else { '\\' }
            } else if shift {
                '/'
            } else {
                '\\'
            }
        }
        Key::Comma => {
            if layout == KeyboardLayout::Us {
                if shift { '<' } else { ',' }
            } else {
                letter('б', 'Б', modifiers)
            }
        }
        Key::Period => {
            if layout == KeyboardLayout::Us {
                if shift { '>' } else { '.' }
            } else {
                letter('ю', 'Ю', modifiers)
            }
        }
        Key::Slash => {
            if layout == KeyboardLayout::Us {
                if shift { '?' } else { '/' }
            } else if shift {
                ','
            } else {
                '.'
            }
        }
        _ => return None,
    };
    Some(value)
}

/// Handles the documented Shift+Alt layout-switch chord. The active layout
/// is displayed in the terminal status area.
/// Modifier-key repeat events are ignored, and unrelated keys cannot retrigger
/// the switch while the chord remains held.
pub fn handle_layout_shortcut(
    layout: &mut KeyboardLayout,
    chord_active: &mut bool,
    chord_used: &mut bool,
    key: Key,
    modifiers: u8,
    pressed: bool,
    repeat: bool,
) -> bool {
    let chord = modifiers & (INPUT_MODIFIER_ALT | INPUT_MODIFIER_SHIFT)
        == (INPUT_MODIFIER_ALT | INPUT_MODIFIER_SHIFT);
    let modifier_key = matches!(
        key,
        Key::LeftShift | Key::RightShift | Key::LeftAlt | Key::RightAlt
    );

    if pressed {
        if modifier_key {
            if repeat {
                return false;
            }
            if chord {
                if !*chord_active {
                    *chord_active = true;
                    *chord_used = false;
                }
            } else {
                *chord_active = false;
                *chord_used = false;
            }
        } else if chord && *chord_active {
            // A third key means this is a shortcut such as Alt+Shift+Right,
            // not a standalone layout-switch chord.
            *chord_used = true;
        } else if !chord && *chord_active {
            *chord_active = false;
            *chord_used = false;
        }
        return false;
    }

    if modifier_key && *chord_active && !chord {
        let toggle = !*chord_used;
        *chord_active = false;
        *chord_used = false;
        if toggle {
            *layout = match *layout {
                KeyboardLayout::Us => KeyboardLayout::Russian,
                KeyboardLayout::Russian => KeyboardLayout::Us,
            };
            return true;
        }
    } else if !chord && *chord_active {
        *chord_active = false;
        *chord_used = false;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_abi::INPUT_MODIFIER_CONTROL;

    #[test]
    fn russian_layout_maps_letters_and_punctuation() {
        assert_eq!(translate(KeyboardLayout::Russian, Key::Q, 0), Some('й'));
        assert_eq!(
            translate(KeyboardLayout::Russian, Key::Q, INPUT_MODIFIER_SHIFT),
            Some('Й')
        );
        assert_eq!(translate(KeyboardLayout::Russian, Key::Grave, 0), Some('ё'));
        assert_eq!(
            translate(KeyboardLayout::Russian, Key::Digit3, INPUT_MODIFIER_SHIFT),
            Some('№')
        );
        assert_eq!(translate(KeyboardLayout::Russian, Key::Slash, 0), Some('.'));
        assert_eq!(
            translate(
                KeyboardLayout::Russian,
                Key::LeftBracket,
                INPUT_MODIFIER_CAPS_LOCK
            ),
            Some('Х')
        );
    }

    #[test]
    fn russian_letters_follow_shift_and_caps_lock_without_forcing_uppercase() {
        assert_eq!(translate(KeyboardLayout::Russian, Key::Q, 0), Some('й'));
        assert_eq!(
            translate(KeyboardLayout::Russian, Key::Q, INPUT_MODIFIER_CAPS_LOCK),
            Some('Й')
        );
        assert_eq!(
            translate(KeyboardLayout::Russian, Key::Q, INPUT_MODIFIER_SHIFT),
            Some('Й')
        );
        assert_eq!(
            translate(
                KeyboardLayout::Russian,
                Key::Q,
                INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_CAPS_LOCK
            ),
            Some('й')
        );
        assert_eq!(
            translate(
                KeyboardLayout::Russian,
                Key::Digit3,
                INPUT_MODIFIER_CAPS_LOCK
            ),
            Some('3')
        );
        assert_eq!(
            translate(
                KeyboardLayout::Russian,
                Key::Digit3,
                INPUT_MODIFIER_CAPS_LOCK | INPUT_MODIFIER_SHIFT
            ),
            Some('№')
        );
    }

    #[test]
    fn shift_and_caps_lock_use_xor_for_letters() {
        assert_eq!(translate(KeyboardLayout::Us, Key::A, 0), Some('a'));
        assert_eq!(
            translate(KeyboardLayout::Us, Key::A, INPUT_MODIFIER_CAPS_LOCK),
            Some('A')
        );
        assert_eq!(
            translate(KeyboardLayout::Us, Key::A, INPUT_MODIFIER_SHIFT),
            Some('A')
        );
        assert_eq!(
            translate(
                KeyboardLayout::Us,
                Key::A,
                INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_CAPS_LOCK
            ),
            Some('a')
        );
        assert_eq!(
            translate(KeyboardLayout::Us, Key::Digit1, INPUT_MODIFIER_CAPS_LOCK),
            Some('1')
        );
    }

    #[test]
    fn non_text_keys_are_not_fabricated() {
        assert_eq!(translate(KeyboardLayout::Us, Key::Escape, 0), None);
        assert_eq!(translate(KeyboardLayout::Us, Key::F1, 0), None);
    }

    #[test]
    fn shift_alt_layout_shortcut_requires_a_modifier_only_chord_tap() {
        let mut layout = KeyboardLayout::Us;
        let mut chord_active = false;
        let mut chord_used = false;

        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::LeftShift,
            INPUT_MODIFIER_SHIFT,
            true,
            false,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::LeftAlt,
            INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_ALT,
            true,
            false,
        ));
        assert_eq!(layout, KeyboardLayout::Us);

        // A standalone chord toggles on key-up, after both modifiers were tapped.
        assert!(handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::LeftAlt,
            INPUT_MODIFIER_SHIFT,
            false,
            false,
        ));
        assert_eq!(layout, KeyboardLayout::Russian);
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::LeftShift,
            0,
            false,
            false,
        ));

        // Alt+Shift+letter is a different shortcut and must not switch layouts.
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::RightAlt,
            INPUT_MODIFIER_ALT,
            true,
            false,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::RightShift,
            INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_ALT,
            true,
            false,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::RightAlt,
            INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_ALT,
            true,
            true,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::Q,
            INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_ALT,
            true,
            false,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::Q,
            INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_ALT,
            false,
            false,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::RightShift,
            INPUT_MODIFIER_ALT,
            false,
            false,
        ));
        assert_eq!(layout, KeyboardLayout::Russian);

        // Releasing Shift while Alt remains held rearms the next chord.
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::RightAlt,
            0,
            false,
            false,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::LeftAlt,
            INPUT_MODIFIER_ALT,
            true,
            false,
        ));
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::LeftShift,
            INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_ALT,
            true,
            false,
        ));
        assert!(handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::LeftShift,
            INPUT_MODIFIER_ALT,
            false,
            false,
        ));
        assert_eq!(layout, KeyboardLayout::Us);
    }
    #[test]
    fn old_control_shift_space_chord_does_not_change_layout() {
        let mut layout = KeyboardLayout::Us;
        let mut chord_active = false;
        let mut chord_used = false;
        assert!(!handle_layout_shortcut(
            &mut layout,
            &mut chord_active,
            &mut chord_used,
            Key::Space,
            INPUT_MODIFIER_CONTROL | INPUT_MODIFIER_SHIFT,
            true,
            false,
        ));
        assert_eq!(layout, KeyboardLayout::Us);
    }
}
