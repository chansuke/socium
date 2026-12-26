//! Seeing and operating the user's desktop (ADR 28). [`x11`] draws the
//! windows the user allowed and sends input to them; who is allowed what is
//! the caller's [`Guard`], asked again for every single input.
use std::path::PathBuf;

mod keys;
#[cfg(target_os = "linux")]
pub mod x11;

pub use keys::Chord;

/// What the user lets the model do in an application, from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    /// Its windows are painted over and take no input.
    Hidden,
    /// Its windows are shown.
    View,
    /// Also left clicks and scrolling, without modifier keys.
    Click,
    /// Also any other input.
    Full,
}

/// The application that owns a window. The process is the one the X server
/// names, not the one the window claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub pid: u32,
    /// The program the process runs, with links resolved.
    pub executable: PathBuf,
    /// The class part of `WM_CLASS`, which the window claims itself: use it
    /// only to narrow a permission.
    pub class: String,
}

impl App {
    /// What to call it in a message.
    pub fn name(&self) -> String {
        if !self.class.is_empty() {
            return self.class.clone();
        }
        self.executable.file_name().map_or_else(
            || "unknown".into(),
            |name| name.to_string_lossy().into_owned(),
        )
    }
}

/// Decides, right before each input, whether it may be sent.
///
/// Both methods run while the X server serves no one else, so they must
/// return quickly and must not wait for another program.
pub trait Guard {
    fn access(&self, app: &App) -> Access;
    /// The reason to stop here, such as the user having pressed Escape.
    fn stop_reason(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DesktopError {
    /// The input would have reached something it may not.
    #[error("{0}")]
    Blocked(String),
    /// [`Guard::stop_reason`] stopped it. Earlier inputs were sent.
    #[error("Stopped: {0}")]
    Stopped(String),
    /// The request itself is wrong.
    #[error("{0}")]
    Invalid(String),
    /// The display cannot be used.
    #[error("The display cannot be used: {0}")]
    Display(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// An area of the desktop in its own pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    fn right(self) -> i32 {
        self.x.saturating_add_unsigned(self.width)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add_unsigned(self.height)
    }

    pub fn contains(self, point: Point) -> bool {
        (self.x..self.right()).contains(&point.x) && (self.y..self.bottom()).contains(&point.y)
    }

    /// The part inside both, unless they do not meet.
    pub fn intersection(self, other: Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let width = u32::try_from(self.right().min(other.right()) - x).ok()?;
        let height = u32::try_from(self.bottom().min(other.bottom()) - y).ok()?;
        (width > 0 && height > 0).then_some(Rect {
            x,
            y,
            width,
            height,
        })
    }
}

/// How a picture sent to the model maps to the desktop: `area`, scaled to
/// `width` by `height`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub area: Rect,
    pub width: u32,
    pub height: u32,
}

impl View {
    /// `area` scaled down, never up, so no side is longer than `max_edge`.
    pub fn fit(area: Rect, max_edge: u32) -> Self {
        let longest = area.width.max(area.height);
        let scale = |side: u32| {
            if longest <= max_edge {
                return side;
            }
            let scaled = (u64::from(side) * u64::from(max_edge) + u64::from(longest) / 2)
                / u64::from(longest);
            u32::try_from(scaled).unwrap_or(max_edge).max(1)
        };
        Self {
            area,
            width: scale(area.width),
            height: scale(area.height),
        }
    }

    /// The desktop pixel at the middle of the picture's pixel (`x`, `y`).
    pub fn to_desktop(self, x: i64, y: i64) -> Result<Point, DesktopError> {
        let along = |at: i64, shown: u32, real: u32, start: i32| {
            let inside = u32::try_from(at).ok().filter(|at| *at < shown)?;
            let real_at =
                (2 * u64::from(inside) + 1) * u64::from(real) / (2 * u64::from(shown).max(1));
            start.checked_add(i32::try_from(real_at).ok()?)
        };
        along(x, self.width, self.area.width, self.area.x)
            .zip(along(y, self.height, self.area.height, self.area.y))
            .map(|(x, y)| Point { x, y })
            .ok_or_else(|| {
                DesktopError::Invalid(format!(
                    "({x}, {y}) is outside the screenshot, which is {}x{}",
                    self.width, self.height
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND_SCREEN: Rect = Rect {
        x: 1440,
        y: -200,
        width: 2560,
        height: 1440,
    };

    #[test]
    fn a_point_of_a_scaled_picture_returns_to_the_pixel_it_shows() {
        let view = View::fit(SECOND_SCREEN, 1600);
        assert_eq!((view.width, view.height), (1600, 900));
        // Each pixel of the picture maps into the area it was made from.
        for (x, y) in [(0, 0), (799, 450), (1599, 899)] {
            let point = view.to_desktop(x, y).unwrap();
            assert!(SECOND_SCREEN.contains(point));
            let back = |at: i32, start: i32| i64::from(at - start) * 1600 / 2560;
            assert_eq!((back(point.x, 1440), back(point.y, -200)), (x, y));
        }
        for (x, y) in [(-1, 0), (1600, 0), (0, 900), (i64::MAX, 0)] {
            assert!(matches!(
                view.to_desktop(x, y),
                Err(DesktopError::Invalid(_))
            ));
        }
    }

    #[test]
    fn a_small_area_is_not_scaled_up() {
        let area = Rect {
            x: 5,
            y: 6,
            width: 300,
            height: 200,
        };
        let view = View::fit(area, 1600);
        assert_eq!((view.width, view.height), (300, 200));
        assert_eq!(view.to_desktop(10, 20).unwrap(), Point { x: 15, y: 26 });
    }

    #[test]
    fn areas_that_only_touch_do_not_meet() {
        let at = |x, width| Rect {
            x,
            y: 0,
            width,
            height: 10,
        };
        assert_eq!(at(0, 10).intersection(at(10, 5)), None);
        assert_eq!(at(0, 10).intersection(at(-5, 7)), Some(at(0, 2)));
    }
}
