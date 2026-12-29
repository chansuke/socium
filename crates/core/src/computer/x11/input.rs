//! Keyboard and mouse input. Each input is sent in the same moment as the
//! check of the window that will receive it: the server serves no other
//! program in between, so no window can slip under a click.
use super::{Access, Desktop, DesktopError, Guard, Point, check, coordinates, proceed};
use crate::computer::Chord;
use crate::computer::keys::{ALT, CONTROL, SHIFT, SUPER, keysym, unicode_keysym};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, GrabMode22, GrabOwner, GrabType};
use x11rb::protocol::xproto::{
    AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeWindowAttributesAux,
    ClientMessageEvent, ConnectionExt as _, EventMask, GrabMode, GrabStatus, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, KeyButMask, MOTION_NOTIFY_EVENT, ModMask, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;

/// Most wheel steps of one scroll, on each axis.
const MAX_SCROLL_STEPS: u32 = 50;
/// Programs read the keyboard layout again after a key changes its symbol.
/// This is long enough for them before the first press, and before the
/// symbol goes away again once they have handled the keys.
const LAYOUT_SETTLES: Duration = Duration::from_millis(10);
const LAYOUT_IS_READ: Duration = Duration::from_millis(50);
/// How long a busy program may take to handle the keys it was sent.
const KEYS_ARE_HANDLED: Duration = Duration::from_secs(1);
const REPLY_CHECK: Duration = Duration::from_millis(2);
/// Between two steps of a drag, so programs see a movement.
const DRAG_STEP: Duration = Duration::from_millis(15);
const DRAG_STEPS: i32 = 12;
/// How often a held key's window is checked again.
const HOLD_CHECK: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Button {
    fn code(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Middle => 2,
            Self::Right => 3,
        }
    }
}

/// What must be undone when an action ends early.
#[derive(Default)]
pub(super) struct Held {
    keys: RefCell<Vec<u8>>,
    /// The button that is down, and where it was pressed.
    button: Cell<Option<(u8, Point)>>,
    /// Unused keys that were given a symbol.
    borrowed: RefCell<Vec<u8>>,
    /// How often a program was asked whether it has handled its keys, which
    /// tells the answers apart.
    questions: Cell<u32>,
}

/// The keyboard layout, as programs see it.
pub(super) struct Layout {
    first: u8,
    columns: usize,
    symbols: Vec<u32>,
}

impl Layout {
    /// The key for `symbol`, and whether it needs Shift. Only the first
    /// layout is read; with another one active, keys are borrowed instead.
    pub(super) fn key(&self, symbol: u32) -> Option<(u8, bool)> {
        (self.first..=u8::MAX)
            .zip(self.symbols.chunks(self.columns))
            .find_map(|(code, symbols)| {
                let level = symbols.iter().take(2).position(|other| *other == symbol)?;
                Some((code, level == 1))
            })
    }

    fn unused(&self) -> Vec<u8> {
        (self.first..=u8::MAX)
            .zip(self.symbols.chunks(self.columns))
            .filter(|(_, symbols)| symbols.iter().all(|symbol| *symbol == x11rb::NO_SYMBOL))
            .map(|(code, _)| code)
            .collect()
    }
}

/// Where an input goes.
#[derive(Clone, Copy)]
enum Target {
    Point(Point),
    Focus,
}

impl Desktop {
    pub fn move_to(&self, at: Point, guard: &dyn Guard) -> Result<(), DesktopError> {
        let needed = if self.held.button.get().is_some() {
            Access::Full
        } else {
            Access::Click
        };
        self.or_let_go(self.at(Target::Point(at), needed, guard, |_| Ok(())))
    }

    /// Presses and releases `button` `count` times while `modifiers` are
    /// down.
    pub fn click(
        &self,
        at: Point,
        button: Button,
        count: u8,
        modifiers: Option<&Chord>,
        guard: &dyn Guard,
    ) -> Result<(), DesktopError> {
        if !(1..=3).contains(&count) {
            return Err(DesktopError::Invalid(
                "Click one to three times at once".into(),
            ));
        }
        let needed = if button == Button::Left && modifiers.is_none() {
            Access::Click
        } else {
            Access::Full
        };
        let modifiers = self.modifier_keys(modifiers)?;
        self.or_let_go(self.at(Target::Point(at), needed, guard, |_| {
            self.with_keys(&modifiers, || {
                for _ in 0..count {
                    self.fake(BUTTON_PRESS_EVENT, button.code())?;
                    self.fake(BUTTON_RELEASE_EVENT, button.code())?;
                }
                Ok(())
            })
        }))
    }

    /// Presses `button` and keeps it down until [`Self::release_button`],
    /// [`Self::let_go`], or a failed input.
    pub fn press_button(
        &self,
        at: Point,
        button: Button,
        guard: &dyn Guard,
    ) -> Result<(), DesktopError> {
        if self.held.button.get().is_some() {
            return Err(DesktopError::Invalid("A button is already down".into()));
        }
        self.or_let_go(self.at(Target::Point(at), Access::Full, guard, |_| {
            self.held.button.set(Some((button.code(), at)));
            self.fake(BUTTON_PRESS_EVENT, button.code())
        }))
    }

    /// Releases the button at `at`, if the window there may be used.
    pub fn release_button(&self, at: Point, guard: &dyn Guard) -> Result<(), DesktopError> {
        let Some((button, _)) = self.held.button.get() else {
            return Err(DesktopError::Invalid("No button is down".into()));
        };
        self.or_let_go(self.at(Target::Point(at), Access::Full, guard, |_| {
            self.fake(BUTTON_RELEASE_EVENT, button)?;
            self.held.button.set(None);
            Ok(())
        }))
    }

    /// Drags along `path` with the left button while `modifiers` are down.
    pub fn drag(
        &self,
        path: &[Point],
        modifiers: Option<&Chord>,
        guard: &dyn Guard,
    ) -> Result<(), DesktopError> {
        let [from, .., to] = *path else {
            return Err(DesktopError::Invalid(
                "A drag needs a start and an end".into(),
            ));
        };
        if self.held.button.get().is_some() {
            return Err(DesktopError::Invalid("A button is already down".into()));
        }
        // Refused before anything is picked up.
        self.exclusively(|| {
            let target = self.receiver(Target::Point(to))?;
            check(&self.owner(target), guard, Access::Full)
        })?;
        let modifiers = self.modifier_keys(modifiers)?;
        self.or_let_go(self.at(Target::Point(from), Access::Full, guard, |_| {
            for code in &modifiers {
                self.key_down(*code)?;
            }
            self.held.button.set(Some((Button::Left.code(), from)));
            self.fake(BUTTON_PRESS_EVENT, Button::Left.code())
        }))?;
        let legs = i32::try_from(path.len() - 1).unwrap_or(i32::MAX);
        let steps = (DRAG_STEPS / legs).max(1);
        for leg in path.windows(2) {
            for step in 1..=steps {
                pause(DRAG_STEP);
                let along = |from: i32, to: i32| from + (to - from) * step / steps;
                // The window that took the press receives these, whatever
                // lies under the pointer.
                self.or_let_go(
                    coordinates(Point {
                        x: along(leg[0].x, leg[1].x),
                        y: along(leg[0].y, leg[1].y),
                    })
                    .and_then(|(x, y)| {
                        self.exclusively(|| {
                            proceed(guard)?;
                            self.point_to(x, y)
                        })
                    }),
                )?;
            }
        }
        pause(DRAG_STEP);
        self.release_button(to, guard)?;
        self.or_let_go(modifiers.iter().rev().try_for_each(|code| {
            self.fake(KEY_RELEASE_EVENT, *code)?;
            self.held.keys.borrow_mut().pop();
            Ok(())
        }))
    }

    /// Turns the wheel: positive steps go right and down.
    pub fn scroll(
        &self,
        at: Point,
        right: i32,
        down: i32,
        modifiers: Option<&Chord>,
        guard: &dyn Guard,
    ) -> Result<(), DesktopError> {
        if right.unsigned_abs().max(down.unsigned_abs()) > MAX_SCROLL_STEPS {
            return Err(DesktopError::Invalid(format!(
                "Scroll at most {MAX_SCROLL_STEPS} steps at once"
            )));
        }
        let needed = if modifiers.is_none() {
            Access::Click
        } else {
            Access::Full
        };
        let modifiers = self.modifier_keys(modifiers)?;
        self.or_let_go(self.at(Target::Point(at), needed, guard, |_| {
            self.with_keys(&modifiers, || {
                for (steps, back, forth) in [(down, 4, 5), (right, 6, 7)] {
                    let button = if steps < 0 { back } else { forth };
                    for _ in 0..steps.unsigned_abs() {
                        self.fake(BUTTON_PRESS_EVENT, button)?;
                        self.fake(BUTTON_RELEASE_EVENT, button)?;
                    }
                }
                Ok(())
            })
        }))
    }

    /// Types `text` into the focused window, which is checked again for
    /// every character. Characters the layout lacks are given a key for a
    /// moment. With an input method running, so is every character: it
    /// composes the plain keys, such as `sa` to `さ`, but passes these on.
    pub fn type_text(&self, text: &str, guard: &dyn Guard) -> Result<(), DesktopError> {
        let composed = self.has_input_method()?;
        let symbols = text
            .replace("\r\n", "\n")
            .chars()
            .map(|character| {
                let symbol = keysym(character).ok_or_else(|| {
                    DesktopError::Invalid(format!(
                        "The control character {character:?} cannot be typed"
                    ))
                })?;
                Ok(if composed && !character.is_control() {
                    unicode_keysym(character)
                } else {
                    symbol
                })
            })
            .collect::<Result<Vec<_>, DesktopError>>()?;
        self.or_let_go(self.type_symbols(&symbols, guard))
    }

    /// Whether an input method, such as fcitx or IBus, has announced itself.
    /// Whether it is switched on is known only to itself.
    fn has_input_method(&self) -> Result<bool, DesktopError> {
        let servers = self
            .connection
            .get_property(
                false,
                self.root,
                self.atoms.XIM_SERVERS,
                AtomEnum::ATOM,
                0,
                1,
            )?
            .reply()?;
        Ok(!servers.value.is_empty())
    }

    fn type_symbols(&self, symbols: &[u32], guard: &dyn Guard) -> Result<(), DesktopError> {
        let state = self.connection.query_pointer(self.root)?.reply()?.mask;
        if state.contains(KeyButMask::LOCK) {
            return Err(DesktopError::Invalid(
                "Caps Lock is on, which would change the letters. Press `capslock` first".into(),
            ));
        }
        let layout = self.layout()?;
        let first_layout = first_layout_active(state);
        let known = |symbol: u32| first_layout.then(|| layout.key(symbol)).flatten();
        let unused = layout.unused();
        let mut rest = symbols;
        while !rest.is_empty() {
            // As much as the unused keys can hold at once.
            let mut missing = Vec::new();
            let mut length = 0;
            for symbol in rest {
                if known(*symbol).is_none() && !missing.contains(symbol) {
                    if missing.len() == unused.len() {
                        break;
                    }
                    missing.push(*symbol);
                }
                length += 1;
            }
            if length == 0 {
                return Err(no_free_key());
            }
            let borrowed: Vec<(u32, u8)> = missing.into_iter().zip(unused.clone()).collect();
            self.borrow_keys(&borrowed)?;
            let (now, later) = rest.split_at(length);
            for symbol in now {
                let (code, shift) = borrowed
                    .iter()
                    .find(|(other, _)| other == symbol)
                    .map(|(_, code)| (*code, false))
                    .or_else(|| known(*symbol))
                    .ok_or_else(no_free_key)?;
                let shift = if shift {
                    vec![layout.key(SHIFT).ok_or_else(no_modifier)?.0]
                } else {
                    Vec::new()
                };
                self.at(Target::Focus, Access::Full, guard, |_| {
                    self.with_keys(&shift, || self.with_keys(&[code], || Ok(())))
                })?;
            }
            self.wait_for_keys()?;
            rest = later;
        }
        self.return_keys()
    }

    /// Waits until the focused program has handled the keys it was sent. It
    /// looks a key's symbol up only then, so a borrowed key returned earlier
    /// would type nothing.
    fn wait_for_keys(&self) -> Result<(), DesktopError> {
        // An error means that the keys closed the window while it was looked up.
        if let Ok(Some(top)) = self.focused_top_level() {
            // Its replies go to the root, where they are heard only now.
            let hear = |events| -> Result<(), DesktopError> {
                let events = ChangeWindowAttributesAux::new().event_mask(events);
                self.connection
                    .change_window_attributes(self.root, &events)?
                    .check()?;
                Ok(())
            };
            // GTK addresses the first, Qt the second.
            hear(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::STRUCTURE_NOTIFY)?;
            let result = self.wait_for_reply(top);
            hear(EventMask::NO_EVENT)?;
            while self.connection.poll_for_event()?.is_some() {}
            result?;
        }
        if !self.held.borrowed.borrow().is_empty() {
            pause(LAYOUT_IS_READ);
        }
        Ok(())
    }

    /// Asks the program of `top` for a sign of life, as window managers do.
    /// It answers after the events before the question.
    fn wait_for_reply(&self, top: Window) -> Result<(), DesktopError> {
        let window = self.client_window(top).unwrap_or(top);
        let (protocols, ping) = (self.atoms.WM_PROTOCOLS, self.atoms._NET_WM_PING);
        let answers = self
            .connection
            .get_property(false, window, protocols, AtomEnum::ATOM, 0, 64)?
            .reply()
            .is_ok_and(|list| {
                list.value32()
                    .is_some_and(|mut atoms| atoms.any(|atom| atom == ping))
            });
        if !answers {
            return Ok(());
        }
        let question = self.held.questions.get().wrapping_add(1);
        self.held.questions.set(question);
        let message =
            ClientMessageEvent::new(32, window, protocols, [ping, question, window, 0, 0]);
        let sent = self
            .connection
            .send_event(false, window, EventMask::NO_EVENT, message)?
            .check();
        if sent.is_err() {
            // The keys closed the window.
            return Ok(());
        }
        let end = Instant::now() + KEYS_ARE_HANDLED;
        while Instant::now() < end {
            match self.connection.poll_for_event()? {
                Some(Event::ClientMessage(reply))
                    if reply.type_ == protocols
                        && reply.data.as_data32()[..3] == [ping, question, window] =>
                {
                    return Ok(());
                }
                Some(Event::UnmapNotify(gone)) if gone.window == top => return Ok(()),
                Some(_) => {}
                None => pause(REPLY_CHECK),
            }
        }
        Ok(())
    }

    /// Presses and releases `chord` `count` times in the focused window.
    pub fn press(&self, chord: &Chord, count: u8, guard: &dyn Guard) -> Result<(), DesktopError> {
        self.or_let_go((|| {
            let keys = self.chord_keys(chord)?;
            for _ in 0..count {
                self.at(Target::Focus, Access::Full, guard, |state| {
                    self.refuse_desktop_shortcut(&keys, state)?;
                    let codes: Vec<u8> = keys.iter().map(|(code, _)| *code).collect();
                    self.with_keys(&codes, || Ok(()))
                })?;
            }
            self.wait_for_keys()?;
            self.return_keys()
        })())
    }

    /// Keeps `chord` down for `duration`, and lets go at once when the focus
    /// moves to a window that may not be used.
    pub fn hold(
        &self,
        chord: &Chord,
        duration: Duration,
        guard: &dyn Guard,
    ) -> Result<(), DesktopError> {
        let result = (|| {
            let keys = self.chord_keys(chord)?;
            self.at(Target::Focus, Access::Full, guard, |state| {
                self.refuse_desktop_shortcut(&keys, state)?;
                for (code, _) in &keys {
                    self.key_down(*code)?;
                }
                Ok(())
            })?;
            let end = Instant::now() + duration;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(());
                }
                pause(left.min(HOLD_CHECK));
                self.exclusively(|| {
                    proceed(guard)?;
                    let window = self.receiver(Target::Focus)?;
                    check(&self.owner(window), guard, Access::Full)
                })?;
            }
        })();
        self.let_go();
        result
    }

    /// Releases every key and button that is down and gives borrowed keys
    /// back. Also happens when an input fails and when this is dropped.
    pub fn let_go(&self) {
        for code in self.held.keys.take().into_iter().rev() {
            let _ = self.fake(KEY_RELEASE_EVENT, code);
        }
        if let Some((button, pressed_at)) = self.held.button.take() {
            // What is being dragged is not dropped where it happens to be.
            if let Ok((x, y)) = coordinates(pressed_at) {
                let _ = self.point_to(x, y);
            }
            let _ = self.fake(BUTTON_RELEASE_EVENT, button);
        }
        let _ = self.return_keys();
        let _ = self.connection.flush();
    }

    fn or_let_go<T>(&self, result: Result<T, DesktopError>) -> Result<T, DesktopError> {
        if result.is_err() {
            self.let_go();
        }
        result
    }

    /// Checks who receives the input, and sends it before anything can
    /// change. `send` gets the modifiers that are active.
    fn at(
        &self,
        target: Target,
        needed: Access,
        guard: &dyn Guard,
        send: impl FnOnce(KeyButMask) -> Result<(), DesktopError>,
    ) -> Result<(), DesktopError> {
        self.exclusively(|| {
            proceed(guard)?;
            let window = self.receiver(target)?;
            check(&self.owner(window), guard, needed)?;
            let state = self.connection.query_pointer(self.root)?.reply()?.mask;
            self.refuse_while_user_holds(state)?;
            if let Target::Point(point) = target {
                let (x, y) = coordinates(point)?;
                self.point_to(x, y)?;
                let now = self.connection.query_pointer(self.root)?.reply()?;
                if (now.root_x, now.root_y) != (x, y) || now.child != window {
                    return Err(DesktopError::Blocked(
                        "The pointer could not be moved there".into(),
                    ));
                }
            }
            send(state)
        })
    }

    fn receiver(&self, target: Target) -> Result<Window, DesktopError> {
        match target {
            Target::Point(point) => self.top_level_at(point)?.ok_or_else(|| {
                DesktopError::Blocked("Only the desktop background is there".into())
            }),
            Target::Focus => self.focused_top_level()?.ok_or_else(|| {
                DesktopError::Blocked(
                    "No window has the keyboard focus. Click the one to type into first".into(),
                )
            }),
        }
    }

    /// A key the user holds would turn a letter into a shortcut.
    fn refuse_while_user_holds(&self, state: KeyButMask) -> Result<(), DesktopError> {
        let keys = if self.held.keys.borrow().is_empty() {
            KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4
        } else {
            // Those of a drag, which are not the user's.
            KeyButMask::default()
        };
        let buttons = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
        let watched = if self.held.button.get().is_some() {
            keys
        } else {
            keys | buttons
        };
        if u16::from(state) & u16::from(watched) != 0 {
            return Err(DesktopError::Blocked(
                "The user is holding a key or a mouse button".into(),
            ));
        }
        Ok(())
    }

    /// Refuses keys that another program takes before the focused window
    /// sees them, such as the desktop's own shortcuts.
    fn refuse_desktop_shortcut(
        &self,
        keys: &[(u8, u16)],
        state: KeyButMask,
    ) -> Result<(), DesktopError> {
        let masters: Vec<u16> = self
            .connection
            .xinput_xi_query_device(xinput::Device::ALL_MASTER)?
            .reply()?
            .infos
            .into_iter()
            .filter(|device| device.type_ == xinput::DeviceType::MASTER_KEYBOARD)
            .map(|device| device.deviceid)
            .chain([
                xinput::Device::ALL_MASTER.into(),
                xinput::Device::ALL.into(),
            ])
            .collect();
        let mut modifiers = u16::from(state) & 0xff;
        for (code, modifier) in keys {
            // Only one program can grab a key, so the server's refusal says
            // that another has it. Nothing is pressed in between.
            let core = self
                .connection
                .grab_key(
                    false,
                    self.root,
                    ModMask::from(modifiers),
                    *code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .check();
            let mut taken = core.is_err();
            if !taken {
                self.connection
                    .ungrab_key(*code, self.root, ModMask::from(modifiers))?
                    .check()?;
            }
            let wanted = [u32::from(modifiers)];
            for device in &masters {
                let refused = self
                    .connection
                    .xinput_xi_passive_grab_device(
                        x11rb::CURRENT_TIME,
                        self.root,
                        x11rb::NONE,
                        u32::from(*code),
                        *device,
                        GrabType::KEYCODE,
                        GrabMode22::ASYNC,
                        GrabMode::ASYNC,
                        GrabOwner::NO_OWNER,
                        &[u32::from(xinput::XIEventMask::KEY_PRESS)],
                        &wanted,
                    )?
                    .reply()?
                    .modifiers;
                if refused
                    .iter()
                    .any(|modifier| modifier.status != GrabStatus::SUCCESS)
                {
                    taken = true;
                } else {
                    self.connection
                        .xinput_xi_passive_ungrab_device(
                            self.root,
                            u32::from(*code),
                            *device,
                            GrabType::KEYCODE,
                            &wanted,
                        )?
                        .check()?;
                }
            }
            if taken {
                return Err(DesktopError::Blocked(
                    "Those keys are a shortcut of the desktop or of another program, which would take them".into(),
                ));
            }
            modifiers |= modifier;
        }
        Ok(())
    }

    /// The keys of `chord` in the order they go down, each with the modifier
    /// bit it sets.
    fn chord_keys(&self, chord: &Chord) -> Result<Vec<(u8, u16)>, DesktopError> {
        let layout = self.layout()?;
        let state = self.connection.query_pointer(self.root)?.reply()?.mask;
        let mut modifiers = chord.modifiers.clone();
        let mut key = None;
        if let Some(symbol) = chord.key {
            let known = first_layout_active(state)
                .then(|| layout.key(symbol))
                .flatten();
            let code = match known {
                Some((code, shift)) => {
                    if shift && !modifiers.contains(&SHIFT) {
                        modifiers.push(SHIFT);
                    }
                    code
                }
                None => {
                    let code = *layout.unused().first().ok_or_else(no_free_key)?;
                    self.borrow_keys(&[(symbol, code)])?;
                    code
                }
            };
            key = Some((code, 0));
        }
        let mut keys = Vec::new();
        for modifier in modifiers {
            let (code, _) = layout.key(modifier).ok_or_else(no_modifier)?;
            keys.push((code, modifier_bit(modifier)));
        }
        keys.extend(key);
        Ok(keys)
    }

    fn modifier_keys(&self, chord: Option<&Chord>) -> Result<Vec<u8>, DesktopError> {
        let Some(chord) = chord else {
            return Ok(Vec::new());
        };
        if chord.key.is_some() {
            return Err(DesktopError::Invalid(
                "Only modifier keys such as `ctrl` can be held during a click or scroll".into(),
            ));
        }
        Ok(self
            .chord_keys(chord)?
            .into_iter()
            .map(|(code, _)| code)
            .collect())
    }

    fn with_keys(
        &self,
        codes: &[u8],
        body: impl FnOnce() -> Result<(), DesktopError>,
    ) -> Result<(), DesktopError> {
        for code in codes {
            self.key_down(*code)?;
        }
        body()?;
        for code in codes.iter().rev() {
            self.fake(KEY_RELEASE_EVENT, *code)?;
            self.held.keys.borrow_mut().pop();
        }
        Ok(())
    }

    fn key_down(&self, code: u8) -> Result<(), DesktopError> {
        self.held.keys.borrow_mut().push(code);
        self.fake(KEY_PRESS_EVENT, code)
    }

    fn fake(&self, kind: u8, detail: u8) -> Result<(), DesktopError> {
        self.connection
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)?
            .check()?;
        Ok(())
    }

    fn point_to(&self, x: i16, y: i16) -> Result<(), DesktopError> {
        self.connection
            .xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                self.root,
                x,
                y,
                0,
            )?
            .check()?;
        Ok(())
    }

    pub(super) fn layout(&self) -> Result<Layout, DesktopError> {
        let setup = self.connection.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let mapping = self
            .connection
            .get_keyboard_mapping(first, last - first + 1)?
            .reply()?;
        Ok(Layout {
            first,
            columns: usize::from(mapping.keysyms_per_keycode).max(1),
            symbols: mapping.keysyms,
        })
    }

    /// Gives unused keys a symbol and lets programs notice.
    fn borrow_keys(&self, keys: &[(u32, u8)]) -> Result<(), DesktopError> {
        if keys.is_empty() {
            return Ok(());
        }
        for (symbol, code) in keys {
            let mut borrowed = self.held.borrowed.borrow_mut();
            if !borrowed.contains(code) {
                borrowed.push(*code);
            }
            drop(borrowed);
            self.connection
                .change_keyboard_mapping(1, *code, 2, &[*symbol, *symbol])?
                .check()?;
        }
        pause(LAYOUT_SETTLES);
        Ok(())
    }

    fn return_keys(&self) -> Result<(), DesktopError> {
        let codes: BTreeSet<u8> = self.held.borrowed.take().into_iter().collect();
        for code in codes {
            self.connection
                .change_keyboard_mapping(1, code, 1, &[x11rb::NO_SYMBOL])?
                .check()?;
        }
        Ok(())
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.let_go();
    }
}

/// The state holds the number of the active layout above the buttons.
fn first_layout_active(state: KeyButMask) -> bool {
    (u16::from(state) >> 13) & 3 == 0
}

fn modifier_bit(symbol: u32) -> u16 {
    match symbol {
        SHIFT => ModMask::SHIFT.into(),
        CONTROL => ModMask::CONTROL.into(),
        ALT => ModMask::M1.into(),
        SUPER => ModMask::M4.into(),
        _ => 0,
    }
}

fn no_free_key() -> DesktopError {
    DesktopError::Display("the keyboard layout has no free key for a missing character".into())
}

fn no_modifier() -> DesktopError {
    DesktopError::Display("the keyboard layout lacks a modifier key".into())
}

#[expect(
    clippy::disallowed_methods,
    reason = "X programs send no reply when they have handled an input or a layout change"
)]
fn pause(duration: Duration) {
    std::thread::sleep(duration);
}
