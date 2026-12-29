//! The `computer` tool: a list of actions on the screen, run in order.
use super::{Shown, State, TICK, Turn, message};
use crate::computer::x11::{Button, Frame, Screen, Selection};
use crate::computer::{Access, App, Chord, Guard, Point, Rect, View};
use crate::constants::COMPUTER_TOOL_NAME;
use crate::conversation::{ToolContent, ToolDefinition};
use crate::progress::AgentProgress;
use crate::tool_error::ToolError;
use serde::Deserialize;
use serde_json::json;
use std::time::{Duration, Instant};

/// Longest side of a picture sent to the model.
const MAX_EDGE: u32 = 1_600;
const MAX_ACTIONS: usize = 30;
const MAX_TEXT: usize = 10_000;
/// As long as Anthropic's tool may ask for.
const MAX_SECONDS: f64 = 300.0;
const MAX_PATH: usize = 200;
/// How long the screen may keep changing before it is shown anyway.
const SETTLE: Duration = Duration::from_secs(2);
/// How long it must stay the same to count as done: a program may draw what
/// an action did only after a moment.
const QUIET: Duration = Duration::from_millis(400);

/// Fields as Anthropic's computer tools name them, so a model that knows
/// those writes the same.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Action {
    action: String,
    coordinate: Option<[i64; 2]>,
    start_coordinate: Option<[i64; 2]>,
    text: Option<String>,
    scroll_direction: Option<String>,
    scroll_amount: Option<u32>,
    duration: Option<f64>,
    region: Option<[i64; 4]>,
    repeat: Option<u8>,
    /// Every point of a drag that is not straight, from OpenAI's tool.
    path: Option<Vec<[i64; 2]>>,
}

#[derive(Deserialize)]
struct Input {
    actions: Vec<Action>,
}

pub(super) fn definition() -> ToolDefinition {
    let schema = json!({
        "type": "object",
        "properties": {
            "actions": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_ACTIONS,
                "items": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": [
                                "screenshot", "zoom", "left_click", "right_click", "middle_click",
                                "double_click", "triple_click", "left_click_drag",
                                "left_mouse_down", "left_mouse_up", "mouse_move", "scroll", "type",
                                "key", "hold_key", "wait", "cursor_position"
                            ]
                        },
                        "coordinate": {
                            "type": "array",
                            "items": {"type": "integer"},
                            "description": "[x, y] in pixels of the last screenshot, for mouse_move, clicks, left_mouse_down, left_mouse_up and scroll; the end of left_click_drag. All but mouse_move and left_click_drag act where the pointer is when it is left out."
                        },
                        "start_coordinate": {
                            "type": "array",
                            "items": {"type": "integer"},
                            "description": "Where left_click_drag starts."
                        },
                        "text": {
                            "type": "string",
                            "description": "What to type; the keys for key and hold_key, such as ctrl+s, Return or alt+F4; the modifier keys to hold during a click, drag or scroll, such as ctrl."
                        },
                        "scroll_direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                        "scroll_amount": {"type": "integer", "description": "Wheel steps, 3 when left out."},
                        "duration": {"type": "number", "description": "Seconds for wait and hold_key, at most 300."},
                        "region": {
                            "type": "array",
                            "items": {"type": "integer"},
                            "description": "[x0, y0, x1, y1] of the last screenshot, which zoom shows in full detail."
                        },
                        "repeat": {"type": "integer", "description": "How often key presses the keys, 1 when left out."}
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["actions"],
        "additionalProperties": false
    });
    ToolDefinition {
        name: COMPUTER_TOOL_NAME.into(),
        description: "See and operate the user's real desktop with the mouse and keyboard. Actions run in order and stop at the first that fails; the result ends with a screenshot. \
         Send actions together only when you know where each one lands without seeing the one before. \
         The computer_app tool says what holds for its use.".into(),
        input_schema: schema,
    }
}

pub(super) fn run(
    turn: &Turn<'_>,
    state: &mut State,
    on_progress: &mut dyn FnMut(AgentProgress),
) -> Result<ToolContent, ToolError> {
    let input: Input = serde_json::from_value(turn.call.input.clone())
        .map_err(|err| format!("{COMPUTER_TOOL_NAME}: {err}"))?;
    if input.actions.is_empty() || input.actions.len() > MAX_ACTIONS {
        return Err(format!("Send 1 to {MAX_ACTIONS} actions").into());
    }
    let checks = crate::providers::computer::pending_safety_checks(turn.call.input);
    if !checks.is_empty() {
        turn.ask(
            &format!(
                "The model's provider wants you to confirm this before it goes on: {}",
                checks.join("; ")
            ),
            "Allowing this confirms it to the provider for this call.",
            None,
            None,
            turn.picture(state, None),
            on_progress,
        )?;
    }
    let total = input.actions.len();
    let mut lines = Vec::new();
    let mut images = Vec::new();
    let mut shown = false;
    let mut failed = None;
    for (index, action) in input.actions.iter().enumerate() {
        match perform(turn, state, action, on_progress) {
            Ok((line, image)) => {
                shown = image.is_some();
                lines.push(line);
                images.extend(image);
            }
            Err(err) => {
                state.desktop.let_go();
                lines.push(format!(
                    "Action {} of {total}, {}, failed: {err}",
                    index + 1,
                    action.action
                ));
                if index + 1 < total {
                    lines.push("The actions after it were not run.".into());
                }
                failed = Some(index);
                shown = turn.call.control.is_cancelled();
                break;
            }
        }
    }
    if !shown {
        // The actions are done, so a picture that fails does not undo them.
        match settled(turn, state).and_then(|(screen, frame)| show(turn, state, &screen, &frame)) {
            Ok((line, image)) => {
                lines.push(line);
                images.extend(image);
            }
            Err(err) => lines.push(format!("No screenshot could be taken: {err}")),
        }
    }
    let content = ToolContent::with_images(lines.join("\n"), images);
    Ok(match failed {
        Some(completed) => content.stopped_after(completed),
        None => content,
    })
}

/// Goes over to the screen with `number`, from 1, and shows it.
pub(super) fn switch_screen(
    turn: &Turn<'_>,
    state: &mut State,
    number: usize,
) -> Result<ToolContent, ToolError> {
    let count = state.desktop.screens().map_err(message)?.len();
    if number == 0 || number > count {
        return Err(format!("There are {count} screens, from 1").into());
    }
    state.screen = number - 1;
    state.view = None;
    let (screen, frame) = settled(turn, state)?;
    let (line, image) = show(turn, state, &screen, &frame)?;
    Ok(ToolContent::with_images(line, image.into_iter().collect()))
}

fn perform(
    turn: &Turn<'_>,
    state: &mut State,
    action: &Action,
    on_progress: &mut dyn FnMut(AgentProgress),
) -> Result<Shown, ToolError> {
    turn.refuse_locked_screen()?;
    let name = action.action.as_str();
    let done = |line: String| Ok((line, None));
    let at = |state: &State, point: Option<[i64; 2]>, field: &str| {
        let [x, y] = point.ok_or_else(|| format!("{name} needs {field}"))?;
        view(state)?.to_desktop(x, y).map_err(message)
    };
    let here = |state: &State| match action.coordinate {
        Some(point) => at(state, Some(point), "coordinate"),
        None => state.desktop.pointer().map_err(message),
    };
    let text = || {
        action
            .text
            .as_deref()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| ToolError::from(format!("{name} needs text")))
    };
    match name {
        "screenshot" => {
            let (screen, frame) = settled(turn, state)?;
            show(turn, state, &screen, &frame)
        }
        "zoom" => {
            let [x0, y0, x1, y1] = action.region.ok_or("zoom needs region")?;
            let view = view(state)?;
            let from = view.to_desktop(x0, y0).map_err(message)?;
            // The far corner may lie on the edge.
            let to = view
                .to_desktop(
                    x1.min(i64::from(view.width)) - 1,
                    y1.min(i64::from(view.height)) - 1,
                )
                .map_err(message)?;
            let (Ok(width), Ok(height)) =
                (u32::try_from(to.x - from.x), u32::try_from(to.y - from.y))
            else {
                return Err("region is [x0, y0, x1, y1] with x0 < x1 and y0 < y1".into());
            };
            let area = Rect {
                x: from.x,
                y: from.y,
                width: width + 1,
                height: height + 1,
            };
            let frame = state.desktop.capture(area, turn).map_err(message)?;
            let (png, _) = frame.png(MAX_EDGE).map_err(message)?;
            let image = turn.call.images.save(&png)?;
            Ok((
                format!(
                    "Zoomed to [{x0}, {y0}, {x1}, {y1}]. Coordinates still refer to the last screenshot.{}",
                    hidden(&frame)
                ),
                Some(image),
            ))
        }
        "left_click" | "right_click" | "middle_click" | "double_click" | "triple_click" => {
            let point = here(state)?;
            let (button, count) = match name {
                "right_click" => (Button::Right, 1),
                "middle_click" => (Button::Middle, 1),
                "double_click" => (Button::Left, 2),
                "triple_click" => (Button::Left, 3),
                _ => (Button::Left, 1),
            };
            let modifiers = modifiers(action)?;
            let needed = if button == Button::Left && modifiers.is_none() {
                Access::Click
            } else {
                Access::Full
            };
            let app = require_at(turn, state, point, needed, on_progress)?;
            if button == Button::Middle
                && turn.require_paste(state, Selection::Primary, on_progress)?
            {
                return_to(turn, state, app.as_ref())?;
            }
            state
                .desktop
                .click(point, button, count, modifiers.as_ref(), turn)
                .map_err(message)?;
            done(format!("{name} done"))
        }
        "left_click_drag" => {
            let from = at(state, action.start_coordinate, "start_coordinate")?;
            let to = at(state, action.coordinate, "coordinate")?;
            let between = action.path.as_deref().unwrap_or_default();
            if between.len() > MAX_PATH {
                return Err(format!("A drag has at most {MAX_PATH} points").into());
            }
            let mut path = vec![from];
            // Its ends are the start and the end again.
            for point in between.iter().skip(1).take(between.len().saturating_sub(2)) {
                path.push(at(state, Some(*point), "path")?);
            }
            path.push(to);
            let modifiers = modifiers(action)?;
            require_at(turn, state, from, Access::Full, on_progress)?;
            require_at(turn, state, to, Access::Full, on_progress)?;
            state
                .desktop
                .drag(&path, modifiers.as_ref(), turn)
                .map_err(message)?;
            done("Dragged".into())
        }
        "left_mouse_down" => {
            let point = here(state)?;
            require_at(turn, state, point, Access::Full, on_progress)?;
            state
                .desktop
                .press_button(point, Button::Left, turn)
                .map_err(message)?;
            done("The left button is down".into())
        }
        "left_mouse_up" => {
            let point = here(state)?;
            state.desktop.release_button(point, turn).map_err(message)?;
            done("The left button is up".into())
        }
        "mouse_move" => {
            let point = at(state, action.coordinate, "coordinate")?;
            require_at(turn, state, point, Access::Click, on_progress)?;
            state.desktop.move_to(point, turn).map_err(message)?;
            done("Moved".into())
        }
        "scroll" => {
            let point = here(state)?;
            let steps = i32::try_from(action.scroll_amount.unwrap_or(3))
                .map_err(|_| "scroll_amount is too large")?;
            let (right, down) = match action.scroll_direction.as_deref() {
                Some("up") => (0, -steps),
                Some("down") => (0, steps),
                Some("left") => (-steps, 0),
                Some("right") => (steps, 0),
                _ => return Err("scroll needs scroll_direction: up, down, left or right".into()),
            };
            let modifiers = modifiers(action)?;
            let needed = if modifiers.is_none() {
                Access::Click
            } else {
                Access::Full
            };
            require_at(turn, state, point, needed, on_progress)?;
            state
                .desktop
                .scroll(point, right, down, modifiers.as_ref(), turn)
                .map_err(message)?;
            done("Scrolled".into())
        }
        "type" => {
            let text = text()?;
            if text.chars().count() > MAX_TEXT {
                return Err(format!("Type at most {MAX_TEXT} characters at once").into());
            }
            require_focus(turn, state, on_progress)?;
            state.desktop.type_text(text, turn).map_err(message)?;
            done(format!("Typed {} characters", text.chars().count()))
        }
        "key" | "hold_key" => {
            let chord = Chord::parse(text()?).map_err(message)?;
            let app = require_focus(turn, state, on_progress)?;
            if chord.pastes() && turn.require_paste(state, Selection::Clipboard, on_progress)? {
                return_to(turn, state, app.as_ref())?;
            }
            if name == "hold_key" {
                state
                    .desktop
                    .hold(&chord, seconds(action)?, turn)
                    .map_err(message)?;
            } else {
                let repeat = action.repeat.unwrap_or(1).clamp(1, 100);
                state.desktop.press(&chord, repeat, turn).map_err(message)?;
            }
            done(format!("Pressed {}", text()?))
        }
        "wait" => {
            turn.session.interrupts.pause(seconds(action)?);
            done("Waited".into())
        }
        "cursor_position" => {
            let point = state.desktop.pointer().map_err(message)?;
            let view = view(state)?;
            if !view.area.contains(point) {
                return done("The pointer is on another screen".into());
            }
            let along = |at: i32, start: i32, real: u32, shown: u32| {
                i64::from(at - start) * i64::from(shown) / i64::from(real.max(1))
            };
            done(format!(
                "The pointer is at ({}, {})",
                along(point.x, view.area.x, view.area.width, view.width),
                along(point.y, view.area.y, view.area.height, view.height)
            ))
        }
        other => Err(format!("There is no action `{other}`").into()),
    }
}

/// Asks for the application a pointer input at `point` reaches. Without one,
/// the input itself says why it cannot be sent.
fn require_at(
    turn: &Turn<'_>,
    state: &State,
    point: Point,
    needed: Access,
    on_progress: &mut dyn FnMut(AgentProgress),
) -> Result<Option<App>, ToolError> {
    let app = state.desktop.app_at(point).map_err(message)?;
    if let Some(app) = &app
        && turn.require(state, app, needed, on_progress)?
    {
        return_to(turn, state, Some(app))?;
    }
    Ok(app)
}

fn require_focus(
    turn: &Turn<'_>,
    state: &State,
    on_progress: &mut dyn FnMut(AgentProgress),
) -> Result<Option<App>, ToolError> {
    let app = state.desktop.focused_app().map_err(message)?;
    if let Some(app) = &app
        && turn.require(state, app, Access::Full, on_progress)?
    {
        return_to(turn, state, Some(app))?;
    }
    Ok(app)
}

/// Brings back the application that was in front before the user answered
/// somewhere else.
fn return_to(turn: &Turn<'_>, state: &State, app: Option<&App>) -> Result<(), ToolError> {
    let windows = state.desktop.windows().map_err(message)?;
    if let Some(window) = windows.iter().find(|window| Some(&window.app) == app) {
        turn.bring_forward(&state.desktop, window)?;
    }
    Ok(())
}

fn modifiers(action: &Action) -> Result<Option<Chord>, ToolError> {
    action
        .text
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(|text| Chord::parse(text).map_err(message))
        .transpose()
}

fn seconds(action: &Action) -> Result<Duration, ToolError> {
    let seconds = action.duration.unwrap_or(1.0);
    if !(0.0..=MAX_SECONDS).contains(&seconds) {
        return Err(format!("duration is at most {MAX_SECONDS} seconds").into());
    }
    Ok(Duration::from_secs_f64(seconds))
}

fn screen(state: &State) -> Result<(usize, usize, Screen), ToolError> {
    let mut screens = state.desktop.screens().map_err(message)?;
    let count = screens.len();
    // A monitor may have been unplugged.
    let index = if state.screen < count {
        state.screen
    } else {
        0
    };
    if count == 0 {
        return Err("The display has no screen".into());
    }
    Ok((index, count, screens.swap_remove(index)))
}

fn view(state: &State) -> Result<View, ToolError> {
    match state.view {
        Some(view) => Ok(view),
        None => Ok(View::fit(screen(state)?.2.area, MAX_EDGE)),
    }
}

/// The screen as it is now, as far as `guard` lets it be seen, as a PNG.
pub(super) fn screenshot(state: &State, guard: &dyn Guard) -> Result<Vec<u8>, ToolError> {
    let (_, _, screen) = screen(state)?;
    let frame = state.desktop.capture(screen.area, guard).map_err(message)?;
    Ok(frame.png(MAX_EDGE).map_err(message)?.0)
}

/// The screen once it stops changing, with a name for it.
fn settled(turn: &Turn<'_>, state: &State) -> Result<(String, Frame), ToolError> {
    turn.refuse_locked_screen()?;
    let (index, count, screen) = screen(state)?;
    let name = if count == 1 {
        "the screen".to_string()
    } else {
        format!("screen {} of {count} ({})", index + 1, screen.name)
    };
    let capture = || state.desktop.capture(screen.area, turn).map_err(message);
    let start = Instant::now();
    let mut frame = capture()?;
    let mut changed = Instant::now();
    loop {
        turn.session.interrupts.pause(TICK);
        let next = capture()?;
        if next.pixels != frame.pixels {
            changed = Instant::now();
        }
        if changed.elapsed() >= QUIET || start.elapsed() >= SETTLE {
            return Ok((name, next));
        }
        frame = next;
    }
}

fn show(
    turn: &Turn<'_>,
    state: &mut State,
    screen: &str,
    frame: &Frame,
) -> Result<Shown, ToolError> {
    let (png, view) = frame.png(MAX_EDGE).map_err(message)?;
    let image = turn.call.images.save(&png)?;
    state.view = Some(view);
    Ok((
        format!(
            "Screenshot of {screen}, {}x{}.{}",
            view.width,
            view.height,
            hidden(frame)
        ),
        Some(image),
    ))
}

fn hidden(frame: &Frame) -> String {
    if frame.hidden.is_empty() {
        return String::new();
    }
    let names: Vec<&str> = frame.hidden.iter().map(String::as_str).collect();
    format!(" Gray, because not allowed: {}.", names.join(", "))
}
