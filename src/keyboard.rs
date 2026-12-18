//! XKB keyboard state, keystroke translation, compose and repeat for KMS.
//!
//! Translation helpers are adapted from `gpui_platform_linux` 0.3.0,
//! `src/linux/platform.rs` (`keystroke_from_xkb`, `modifiers_from_xkb`,
//! `capslock_from_xkb`, `keystroke_underlying_dead_key` and
//! `get_xkb_compose_state`). Copyright 2022 - 2025 Zed Industries, Inc.
//! Licensed under Apache-2.0, see LICENSE-APACHE.
//!
//! No key code, keysym, key name or composed text is logged: only the kind of
//! event and the fact that compose changed.

// Retain accessors for inspecting XKB state independently of the event loop.
#![allow(dead_code)]

use crate::KeyboardOptions;
use calloop::{LoopHandle, RegistrationToken, timer::Timer};
use gpui::{
    Capslock, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, ModifiersChangedEvent, PlatformInput,
};
use std::{
    cell::{Cell, RefCell},
    env,
    ffi::OsString,
    rc::Rc,
    time::Duration,
};
use xkbcommon::xkb::{self, KeyDirection, Keycode, Keysym, State};

/// Evdev key codes from libinput become XKB key codes by this offset.
pub const EVDEV_KEYCODE_OFFSET: u32 = 8;

/// One decoded keyboard outcome.
#[derive(Clone, Debug)]
pub enum KeyOutput {
    /// Dispatch this GPUI input.
    Input(PlatformInput),
    /// Begin repeating this held key after the configured delay.
    RepeatStart { keycode: u32, keystroke: Keystroke },
    /// Stop repeating if this key is the one repeating.
    RepeatStop { keycode: u32 },
    /// Ctrl+Alt+Fn: the session layer switches VT.
    VtSwitch(u8),
    /// Compose pre-edit text for the focused GPUI input handler.
    PreEdit(Option<String>),
}

/// XKB state for the seat keyboard.
pub struct Keyboard {
    context: xkb::Context,
    keymap: xkb::Keymap,
    state: State,
    compose: Option<xkb::compose::State>,
    pre_edit: Option<String>,
    modifiers: Modifiers,
    capslock: Capslock,
    vt_switch: bool,
    /// The Fn key that caused a VT switch, swallowed on release.
    vt_key: Option<u32>,
}

impl Keyboard {
    pub fn new(options: &KeyboardOptions, vt_switch: bool) -> anyhow::Result<Self> {
        // Local keymaps need the system XKB include paths.
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        anyhow::ensure!(
            !context.get_raw_ptr().is_null(),
            "libxkbcommon failed to create an XKB context"
        );
        let keymap = xkb::Keymap::new_from_names(
            &context,
            &options.rules,
            &options.model,
            &options.layout,
            &options.variant,
            options.options.clone(),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no XKB keymap for rules={:?} model={:?} layout={:?} variant={:?}",
                options.rules,
                options.model,
                options.layout,
                options.variant
            )
        })?;
        let state = State::new(&keymap);
        let compose = get_xkb_compose_state(&context);
        let modifiers = modifiers_from_xkb(&state);
        let capslock = capslock_from_xkb(&state);
        Ok(Self {
            context,
            keymap,
            state,
            compose,
            pre_edit: None,
            modifiers,
            capslock,
            vt_switch,
            vt_key: None,
        })
    }

    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    pub fn capslock(&self) -> Capslock {
        self.capslock
    }

    /// Process one evdev key event. `keycode` is the libinput/evdev code.
    pub fn key(&mut self, keycode: u32, pressed: bool) -> Vec<KeyOutput> {
        let code = Keycode::new(keycode + EVDEV_KEYCODE_OFFSET);
        let direction = if pressed {
            KeyDirection::Down
        } else {
            KeyDirection::Up
        };
        self.state.update_key(code, direction);

        let mut output = Vec::new();
        let modifiers = modifiers_from_xkb(&self.state);
        let capslock = capslock_from_xkb(&self.state);
        if modifiers != self.modifiers || capslock != self.capslock {
            self.modifiers = modifiers;
            self.capslock = capslock;
            output.push(KeyOutput::Input(PlatformInput::ModifiersChanged(
                ModifiersChangedEvent {
                    modifiers,
                    capslock,
                },
            )));
        }

        let keysym = self.state.key_get_one_sym(code);

        // Ctrl+Alt+Fn is a VT request, not application input. Swallow both
        // edges so the application never sees a dangling press.
        if self.vt_switch {
            if pressed
                && modifiers.control
                && modifiers.alt
                && let Some(n) = vt_number(keycode)
            {
                self.vt_key = Some(keycode);
                output.push(KeyOutput::VtSwitch(n));
                return output;
            }
            if !pressed && self.vt_key == Some(keycode) {
                self.vt_key = None;
                return output;
            }
        }

        if keysym.is_modifier_key() {
            return output;
        }

        if !pressed {
            output.push(KeyOutput::Input(PlatformInput::KeyUp(KeyUpEvent {
                keystroke: keystroke_from_xkb(&self.state, modifiers, code),
            })));
            output.push(KeyOutput::RepeatStop { keycode });
            return output;
        }

        let mut keystroke = keystroke_from_xkb(&self.state, modifiers, code);
        if let Some(mut compose) = self.compose.take() {
            compose.feed(keysym);
            match compose.status() {
                xkb::compose::Status::Composing => {
                    keystroke.key_char = None;
                    self.pre_edit = compose.utf8().or(keystroke_underlying_dead_key(keysym));
                    output.push(KeyOutput::PreEdit(self.pre_edit.clone()));
                }
                xkb::compose::Status::Composed => {
                    self.pre_edit.take();
                    keystroke.key_char = compose.utf8();
                    if let Some(keysym) = compose.keysym() {
                        keystroke.key = xkb::keysym_get_name(keysym);
                    }
                }
                xkb::compose::Status::Cancelled => {
                    // Without an IME commit path the pending pre-edit cannot
                    // be inserted. Drop it and announce the new dead key.
                    self.pre_edit = keystroke_underlying_dead_key(keysym);
                    output.push(KeyOutput::PreEdit(self.pre_edit.clone()));
                    compose.feed(keysym);
                }
                xkb::compose::Status::Nothing => {}
            }
            self.compose = Some(compose);
        }

        output.push(KeyOutput::Input(PlatformInput::KeyDown(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        })));
        if self.keymap.key_repeats(code) {
            output.push(KeyOutput::RepeatStart { keycode, keystroke });
        }
        output
    }

    /// Whether XKB marks this evdev key as repeating. Modifier changes
    /// invalidate an active repeat in the input backend.
    pub fn key_repeats(&self, keycode: u32) -> bool {
        self.keymap
            .key_repeats(Keycode::new(keycode + EVDEV_KEYCODE_OFFSET))
    }

    /// Rebuild a clean state after focus, device or session loss. Releases
    /// stuck modifiers and clears compose without logging any key.
    pub fn reset(&mut self) -> Vec<KeyOutput> {
        self.state = State::new(&self.keymap);
        if let Some(compose) = self.compose.as_mut() {
            compose.reset();
        }
        let had_pre_edit = self.pre_edit.take().is_some();
        self.vt_key = None;
        let mut output = Vec::new();
        let modifiers = modifiers_from_xkb(&self.state);
        let capslock = capslock_from_xkb(&self.state);
        if modifiers != self.modifiers || capslock != self.capslock {
            self.modifiers = modifiers;
            self.capslock = capslock;
            output.push(KeyOutput::Input(PlatformInput::ModifiersChanged(
                ModifiersChangedEvent {
                    modifiers,
                    capslock,
                },
            )));
        }
        if had_pre_edit {
            output.push(KeyOutput::PreEdit(None));
        }
        output
    }

    /// Keep the context alive for compose tables owned by this keyboard.
    pub fn context(&self) -> &xkb::Context {
        &self.context
    }

    /// The current layout index, for a future `on_keyboard_layout_change`.
    pub fn layout(&self) -> u32 {
        self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE)
    }
}

/// F1..F12 evdev codes to VT numbers.
fn vt_number(keycode: u32) -> Option<u8> {
    match keycode {
        59..=68 => Some((keycode - 58) as u8),
        87 => Some(11),
        88 => Some(12),
        _ => None,
    }
}

/// Schedules one repeat timer for the currently held key.
///
/// The timer lives on the calloop loop and the callback only emits through
/// `emit`, never touching the backend's `RefCell`, so a repeat cannot
/// re-enter input dispatch.
pub struct RepeatSource {
    handle: LoopHandle<'static, ()>,
    token: Option<RegistrationToken>,
    generation: Rc<Cell<u64>>,
    current: Rc<Cell<Option<u32>>>,
    delay: Duration,
    /// `None` when the configured rate is zero (repeat disabled).
    interval: Option<Duration>,
    emit: Rc<RefCell<dyn FnMut(PlatformInput)>>,
}

impl RepeatSource {
    pub fn new(
        handle: LoopHandle<'static, ()>,
        delay: Duration,
        hz: u32,
        emit: Rc<RefCell<dyn FnMut(PlatformInput)>>,
    ) -> Self {
        Self {
            handle,
            token: None,
            generation: Rc::new(Cell::new(0)),
            current: Rc::new(Cell::new(None)),
            delay,
            interval: (hz > 0).then(|| Duration::from_secs(1) / hz),
            emit,
        }
    }

    pub fn start(&mut self, keycode: u32, keystroke: Keystroke) {
        self.stop();
        let Some(interval) = self.interval else {
            return;
        };
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.current.set(Some(keycode));

        let current = self.current.clone();
        let expected = self.generation.clone();
        let emit = self.emit.clone();
        let timer = Timer::from_duration(self.delay);
        match self.handle.insert_source(timer, move |deadline, _, _| {
            if expected.get() != generation || current.get() != Some(keycode) {
                return calloop::timer::TimeoutAction::Drop;
            }
            (emit.borrow_mut())(PlatformInput::KeyDown(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: true,
                prefer_character_input: false,
            }));
            calloop::timer::TimeoutAction::ToInstant(deadline + interval)
        }) {
            Ok(token) => self.token = Some(token),
            Err(error) => log::error!("cannot register key repeat timer: {}", error.error),
        }
    }

    pub fn stop_if(&mut self, keycode: u32) {
        if self.current.get() == Some(keycode) {
            self.stop();
        }
    }

    pub fn stop(&mut self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.current.set(None);
        if let Some(token) = self.token.take() {
            self.handle.remove(token);
        }
    }
}

impl Drop for RepeatSource {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Creates an XKB context for keymaps supplied by the platform.
#[allow(dead_code)]
pub fn new_xkb_context() -> anyhow::Result<xkb::Context> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
    anyhow::ensure!(
        !context.get_raw_ptr().is_null(),
        "libxkbcommon failed to create an XKB context"
    );
    Ok(context)
}

pub fn get_xkb_compose_state(context: &xkb::Context) -> Option<xkb::compose::State> {
    let mut locales = Vec::default();
    if let Some(locale) = env::var_os("LC_CTYPE") {
        locales.push(locale);
    }
    locales.push(OsString::from("C"));
    let mut state: Option<xkb::compose::State> = None;
    for locale in locales {
        if let Ok(table) =
            xkb::compose::Table::new_from_locale(context, &locale, xkb::compose::COMPILE_NO_FLAGS)
        {
            state = Some(xkb::compose::State::new(
                &table,
                xkb::compose::STATE_NO_FLAGS,
            ));
            break;
        }
    }
    state
}

pub fn modifiers_from_xkb(keymap_state: &State) -> Modifiers {
    let shift = keymap_state.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE);
    let alt = keymap_state.mod_name_is_active(xkb::MOD_NAME_ALT, xkb::STATE_MODS_EFFECTIVE);
    let control = keymap_state.mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE);
    let platform = keymap_state.mod_name_is_active(xkb::MOD_NAME_LOGO, xkb::STATE_MODS_EFFECTIVE);
    Modifiers {
        shift,
        alt,
        control,
        platform,
        function: false,
    }
}

pub fn capslock_from_xkb(keymap_state: &State) -> Capslock {
    let on = keymap_state.mod_name_is_active(xkb::MOD_NAME_CAPS, xkb::STATE_MODS_EFFECTIVE);
    Capslock { on }
}

pub fn keystroke_from_xkb(state: &State, mut modifiers: Modifiers, keycode: Keycode) -> Keystroke {
    let key_utf32 = state.key_get_utf32(keycode);
    let key_utf8 = state.key_get_utf8(keycode);
    let key_sym = state.key_get_one_sym(keycode);

    let key = match key_sym {
        Keysym::Return => "enter".to_owned(),
        Keysym::Prior => "pageup".to_owned(),
        Keysym::Next => "pagedown".to_owned(),
        Keysym::ISO_Left_Tab => "tab".to_owned(),
        Keysym::KP_Prior => "pageup".to_owned(),
        Keysym::KP_Next => "pagedown".to_owned(),
        Keysym::XF86_Back => "back".to_owned(),
        Keysym::XF86_Forward => "forward".to_owned(),
        Keysym::XF86_Cut => "cut".to_owned(),
        Keysym::XF86_Copy => "copy".to_owned(),
        Keysym::XF86_Paste => "paste".to_owned(),
        Keysym::XF86_New => "new".to_owned(),
        Keysym::XF86_Open => "open".to_owned(),
        Keysym::XF86_Save => "save".to_owned(),

        Keysym::comma => ",".to_owned(),
        Keysym::period => ".".to_owned(),
        Keysym::less => "<".to_owned(),
        Keysym::greater => ">".to_owned(),
        Keysym::slash => "/".to_owned(),
        Keysym::question => "?".to_owned(),

        Keysym::semicolon => ";".to_owned(),
        Keysym::colon => ":".to_owned(),
        Keysym::apostrophe => "'".to_owned(),
        Keysym::quotedbl => "\"".to_owned(),

        Keysym::bracketleft => "[".to_owned(),
        Keysym::braceleft => "{".to_owned(),
        Keysym::bracketright => "]".to_owned(),
        Keysym::braceright => "}".to_owned(),
        Keysym::backslash => "\\".to_owned(),
        Keysym::bar => "|".to_owned(),

        Keysym::grave => "`".to_owned(),
        Keysym::asciitilde => "~".to_owned(),
        Keysym::exclam => "!".to_owned(),
        Keysym::at => "@".to_owned(),
        Keysym::numbersign => "#".to_owned(),
        Keysym::dollar => "$".to_owned(),
        Keysym::percent => "%".to_owned(),
        Keysym::asciicircum => "^".to_owned(),
        Keysym::ampersand => "&".to_owned(),
        Keysym::asterisk => "*".to_owned(),
        Keysym::parenleft => "(".to_owned(),
        Keysym::parenright => ")".to_owned(),
        Keysym::minus => "-".to_owned(),
        Keysym::underscore => "_".to_owned(),
        Keysym::equal => "=".to_owned(),
        Keysym::plus => "+".to_owned(),
        Keysym::space => "space".to_owned(),
        Keysym::BackSpace => "backspace".to_owned(),
        Keysym::Tab => "tab".to_owned(),
        Keysym::Delete => "delete".to_owned(),
        Keysym::Escape => "escape".to_owned(),

        Keysym::Left => "left".to_owned(),
        Keysym::Right => "right".to_owned(),
        Keysym::Up => "up".to_owned(),
        Keysym::Down => "down".to_owned(),
        Keysym::Home => "home".to_owned(),
        Keysym::End => "end".to_owned(),
        Keysym::Insert => "insert".to_owned(),

        _ => {
            let name = xkb::keysym_get_name(key_sym).to_lowercase();
            if key_sym.is_keypad_key() {
                name.replace("kp_", "")
            } else if let Some(key) = key_utf8.chars().next()
                && key_utf8.len() == 1
                && key.is_ascii()
            {
                if key.is_ascii_graphic() {
                    key_utf8.to_lowercase()
                // map ctrl-a to `a`
                // ctrl-0..9 may emit control codes like ctrl-[, but
                // we don't want to map them to `[`
                } else if key_utf32 <= 0x1f
                    && !name.chars().next().is_some_and(|c| c.is_ascii_digit())
                {
                    ((key_utf32 as u8 + 0x40) as char)
                        .to_ascii_lowercase()
                        .to_string()
                } else {
                    name
                }
            } else if let Some(key_en) = guess_ascii(keycode, modifiers.shift) {
                String::from(key_en)
            } else {
                name
            }
        }
    };

    if modifiers.shift {
        // we only include the shift for upper-case letters by convention,
        // so don't include for numbers and symbols, but do include for
        // tab/enter, etc.
        if key.chars().count() == 1 && key.to_lowercase() == key.to_uppercase() {
            modifiers.shift = false;
        }
    }

    // Ignore control characters (and DEL) for the purposes of key_char
    let key_char =
        (key_utf32 >= 32 && key_utf32 != 127 && !key_utf8.is_empty()).then_some(key_utf8);

    Keystroke {
        modifiers,
        key,
        key_char,
    }
}

fn guess_ascii(keycode: Keycode, shift: bool) -> Option<char> {
    let c = match (keycode.raw(), shift) {
        (24, _) => 'q',
        (25, _) => 'w',
        (26, _) => 'e',
        (27, _) => 'r',
        (28, _) => 't',
        (29, _) => 'y',
        (30, _) => 'u',
        (31, _) => 'i',
        (32, _) => 'o',
        (33, _) => 'p',
        (34, false) => '[',
        (34, true) => '{',
        (35, false) => ']',
        (35, true) => '}',
        (38, _) => 'a',
        (39, _) => 's',
        (40, _) => 'd',
        (41, _) => 'f',
        (42, _) => 'g',
        (43, _) => 'h',
        (44, _) => 'j',
        (45, _) => 'k',
        (46, _) => 'l',
        (47, false) => ';',
        (47, true) => ':',
        (48, false) => '\'',
        (48, true) => '"',
        (49, false) => '`',
        (49, true) => '~',
        (51, false) => '\\',
        (51, true) => '|',
        (52, _) => 'z',
        (53, _) => 'x',
        (54, _) => 'c',
        (55, _) => 'v',
        (56, _) => 'b',
        (57, _) => 'n',
        (58, _) => 'm',
        (59, false) => ',',
        (59, true) => '>',
        (60, false) => '.',
        (60, true) => '<',
        (61, false) => '/',
        (61, true) => '?',
        _ => return None,
    };
    Some(c)
}

/// Returns which symbol the dead key represents
/// <https://developer.mozilla.org/en-US/docs/Web/API/UI_Events/Keyboard_event_key_values#dead_keycodes_for_linux>
pub fn keystroke_underlying_dead_key(keysym: Keysym) -> Option<String> {
    match keysym {
        Keysym::dead_grave => Some("`".to_owned()),
        Keysym::dead_acute => Some("´".to_owned()),
        Keysym::dead_circumflex => Some("^".to_owned()),
        Keysym::dead_tilde => Some("~".to_owned()),
        Keysym::dead_macron => Some("¯".to_owned()),
        Keysym::dead_breve => Some("˘".to_owned()),
        Keysym::dead_abovedot => Some("˙".to_owned()),
        Keysym::dead_diaeresis => Some("¨".to_owned()),
        Keysym::dead_abovering => Some("˚".to_owned()),
        Keysym::dead_doubleacute => Some("˝".to_owned()),
        Keysym::dead_caron => Some("ˇ".to_owned()),
        Keysym::dead_cedilla => Some("¸".to_owned()),
        Keysym::dead_ogonek => Some("˛".to_owned()),
        Keysym::dead_iota => Some("ͅ".to_owned()),
        Keysym::dead_voiced_sound => Some("゙".to_owned()),
        Keysym::dead_semivoiced_sound => Some("゚".to_owned()),
        Keysym::dead_belowdot => Some("̣̣".to_owned()),
        Keysym::dead_hook => Some("̡".to_owned()),
        Keysym::dead_horn => Some("̛".to_owned()),
        Keysym::dead_stroke => Some("̶̶".to_owned()),
        Keysym::dead_abovecomma => Some("̓̓".to_owned()),
        Keysym::dead_abovereversedcomma => Some("ʽ".to_owned()),
        Keysym::dead_doublegrave => Some("̏".to_owned()),
        Keysym::dead_belowring => Some("˳".to_owned()),
        Keysym::dead_belowmacron => Some("̱".to_owned()),
        Keysym::dead_belowcircumflex => Some("ꞈ".to_owned()),
        Keysym::dead_belowtilde => Some("̰".to_owned()),
        Keysym::dead_belowbreve => Some("̮".to_owned()),
        Keysym::dead_belowdiaeresis => Some("̤".to_owned()),
        Keysym::dead_invertedbreve => Some("̯".to_owned()),
        Keysym::dead_belowcomma => Some("̦".to_owned()),
        Keysym::dead_currency => None,
        Keysym::dead_lowline => None,
        Keysym::dead_aboveverticalline => None,
        Keysym::dead_belowverticalline => None,
        Keysym::dead_longsolidusoverlay => None,
        Keysym::dead_a => None,
        Keysym::dead_A => None,
        Keysym::dead_e => None,
        Keysym::dead_E => None,
        Keysym::dead_i => None,
        Keysym::dead_I => None,
        Keysym::dead_o => None,
        Keysym::dead_O => None,
        Keysym::dead_u => None,
        Keysym::dead_U => None,
        Keysym::dead_small_schwa => Some("ə".to_owned()),
        Keysym::dead_capital_schwa => Some("Ə".to_owned()),
        Keysym::dead_greek => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::EventLoop;

    fn make_keyboard(vt_switch: bool) -> Keyboard {
        Keyboard::new(
            &KeyboardOptions {
                repeat_delay: Duration::from_millis(1),
                repeat_hz: 1000,
                ..Default::default()
            },
            vt_switch,
        )
        .unwrap()
    }

    fn inputs(output: &[KeyOutput]) -> Vec<&PlatformInput> {
        output
            .iter()
            .filter_map(|item| match item {
                KeyOutput::Input(input) => Some(input),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn letter_shift_and_release_translate_through_xkb() {
        let mut keyboard = make_keyboard(false);
        let down = keyboard.key(30, true); // KEY_A
        let keystroke = match &down[0] {
            KeyOutput::Input(PlatformInput::KeyDown(event)) => event.keystroke.clone(),
            other => panic!("expected key down, got {other:?}"),
        };
        assert_eq!(keystroke.key, "a");
        assert!(matches!(
            down[1],
            KeyOutput::RepeatStart { keycode: 30, .. }
        ));
        assert!(
            !down
                .iter()
                .any(|o| matches!(o, KeyOutput::Input(PlatformInput::ModifiersChanged(_))))
        );

        let shift = keyboard.key(42, true); // KEY_LEFTSHIFT
        assert!(shift.iter().any(|o| matches!(o, KeyOutput::Input(PlatformInput::ModifiersChanged(event)) if event.modifiers.shift)));
        assert!(
            !shift
                .iter()
                .any(|o| matches!(o, KeyOutput::Input(PlatformInput::KeyDown(_))))
        );
        let upper = keyboard.key(30, true);
        assert!(matches!(
            &upper[0],
            KeyOutput::Input(PlatformInput::KeyDown(event))
                if event.keystroke.key == "a"
                    && event.keystroke.key_char.as_deref() == Some("A")
                    && event.keystroke.modifiers.shift
        ));

        let up = keyboard.key(30, false);
        assert!(
            matches!(&up[0], KeyOutput::Input(PlatformInput::KeyUp(event)) if event.keystroke.key == "a")
        );
        assert!(matches!(up[1], KeyOutput::RepeatStop { keycode: 30 }));
        let shift_up = keyboard.key(42, false);
        assert!(shift_up.iter().any(|o| matches!(o, KeyOutput::Input(PlatformInput::ModifiersChanged(event)) if !event.modifiers.shift)));
    }

    #[test]
    fn ctrl_alt_f_keys_switch_vt_and_are_swallowed() {
        let mut keyboard = make_keyboard(true);
        keyboard.key(29, true); // ctrl
        keyboard.key(56, true); // alt
        let switched = keyboard.key(60, true); // F2
        assert!(matches!(switched.last(), Some(KeyOutput::VtSwitch(2))));
        assert!(
            !switched
                .iter()
                .any(|o| matches!(o, KeyOutput::RepeatStart { .. }))
        );
        let release = keyboard.key(60, false);
        assert!(
            !release
                .iter()
                .any(|o| matches!(o, KeyOutput::Input(PlatformInput::KeyUp(_))))
        );
        // Without ctrl+alt the F2 key is ordinary input.
        let plain = make_keyboard(true).key(60, true);
        assert!(
            matches!(&plain[0], KeyOutput::Input(PlatformInput::KeyDown(event)) if event.keystroke.key == "f2")
        );
        // Disabled VT switching keeps ctrl+alt+F2 as application input.
        let mut disabled = make_keyboard(false);
        disabled.key(29, true);
        disabled.key(56, true);
        let kept = disabled.key(60, true);
        assert!(
            kept.iter()
                .any(|o| matches!(o, KeyOutput::Input(PlatformInput::KeyDown(_))))
        );
        assert!(!kept.iter().any(|o| matches!(o, KeyOutput::VtSwitch(_))));
    }

    #[test]
    fn reset_releases_modifiers_and_clears_compose_once() {
        let mut keyboard = make_keyboard(false);
        keyboard.key(42, true);
        let reset = keyboard.reset();
        assert!(reset.iter().any(|o| matches!(o, KeyOutput::Input(PlatformInput::ModifiersChanged(event)) if !event.modifiers.shift)));
        assert!(keyboard.reset().is_empty());
    }

    #[test]
    fn layout_index_is_available_but_not_logged() {
        let keyboard = make_keyboard(false);
        assert_eq!(keyboard.layout(), 0);
        assert!(!keyboard.context().get_raw_ptr().is_null());
    }

    #[test]
    fn key_repeat_follows_the_xkb_keymap() {
        let mut keyboard = make_keyboard(false);
        assert!(keyboard.key_repeats(30)); // KEY_A
        let down = keyboard.key(30, true);
        assert!(
            down.iter()
                .any(|output| matches!(output, KeyOutput::RepeatStart { keycode: 30, .. }))
        );
        // XKB does not repeat modifier keys, and the translator already
        // returns before emitting a key down for them.
        assert!(!keyboard.key_repeats(42)); // KEY_LEFTSHIFT
        let shift = keyboard.key(42, true);
        assert!(
            !shift
                .iter()
                .any(|output| matches!(output, KeyOutput::RepeatStart { .. }))
        );
    }

    #[test]
    fn zero_repeat_rate_schedules_nothing() {
        let mut loop_ = EventLoop::<()>::try_new().unwrap();
        let handle = loop_.handle();
        let seen = Rc::new(Cell::new(0));
        let counter = seen.clone();
        let emit: Rc<RefCell<dyn FnMut(PlatformInput)>> =
            Rc::new(RefCell::new(move |_input: PlatformInput| {
                counter.set(counter.get() + 1)
            }));
        let mut repeat = RepeatSource::new(handle, Duration::from_millis(1), 0, emit);
        repeat.start(
            30,
            Keystroke {
                modifiers: Modifiers::default(),
                key: "a".into(),
                key_char: Some("a".into()),
            },
        );
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(50) {
            loop_.dispatch(Duration::from_millis(5), &mut ()).unwrap();
        }
        assert_eq!(seen.get(), 0);
    }

    #[test]
    fn repeat_timer_emits_held_events_until_stopped() {
        let mut loop_ = EventLoop::<()>::try_new().unwrap();
        let handle = loop_.handle();
        let seen = Rc::new(Cell::new(0));
        let counter = seen.clone();
        let emit: Rc<RefCell<dyn FnMut(PlatformInput)>> =
            Rc::new(RefCell::new(move |input: PlatformInput| {
                if matches!(input, PlatformInput::KeyDown(_)) {
                    counter.set(counter.get() + 1);
                    if counter.get() >= 3 {
                        // A real sink cannot stop the timer from here; the
                        // backend stops it on key up. The test only counts.
                    }
                }
            }));
        let mut repeat = RepeatSource::new(handle, Duration::from_millis(1), 1000, emit);
        repeat.start(
            30,
            Keystroke {
                modifiers: Modifiers::default(),
                key: "a".into(),
                key_char: Some("a".into()),
            },
        );
        let start = std::time::Instant::now();
        while seen.get() < 3 && start.elapsed() < Duration::from_secs(2) {
            loop_.dispatch(Duration::from_millis(10), &mut ()).unwrap();
        }
        assert!(seen.get() >= 3);
        repeat.stop();
        let stopped = seen.get();
        for _ in 0..5 {
            loop_.dispatch(Duration::from_millis(5), &mut ()).unwrap();
        }
        assert_eq!(seen.get(), stopped);
    }
}
