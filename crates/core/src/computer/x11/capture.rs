//! Pictures of the desktop that show only the windows the user allowed.
use super::{Access, Desktop, DesktopError, Guard, Owner, Point, Rect, TopLevel, proceed};
use crate::computer::View;
use image::{Rgb, RgbImage};
use std::collections::BTreeSet;
use x11rb::connection::Connection as _;
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Pixmap};

const BACKGROUND: Rgb<u8> = Rgb([32, 32, 32]);
const COVERED: Rgb<u8> = Rgb([96, 96, 96]);

/// What an area of the desktop shows.
pub struct Frame {
    pub area: Rect,
    /// One pixel for each of the desktop's.
    pub pixels: RgbImage,
    /// Names of applications painted over because they are not allowed.
    pub hidden: BTreeSet<String>,
}

impl Frame {
    /// The picture as a PNG with no side longer than `max_edge`, and how its
    /// pixels map to the desktop.
    pub fn png(&self, max_edge: u32) -> Result<(Vec<u8>, View), DesktopError> {
        let view = View::fit(self.area, max_edge);
        let scaled;
        let picture = if (view.width, view.height) == self.pixels.dimensions() {
            &self.pixels
        } else {
            scaled = image::imageops::resize(
                &self.pixels,
                view.width,
                view.height,
                image::imageops::FilterType::Triangle,
            );
            &scaled
        };
        let mut bytes = std::io::Cursor::new(Vec::new());
        picture
            .write_to(&mut bytes, image::ImageFormat::Png)
            .map_err(|err| DesktopError::Display(err.to_string()))?;
        Ok((bytes.into_inner(), view))
    }
}

/// One step of painting the picture, from the lowest window up.
enum Layer {
    Shown {
        window: TopLevel,
        pixmap: Pixmap,
        visible: Vec<Rect>,
    },
    Covered(Vec<Rect>),
}

impl Desktop {
    /// Draws the windows in `area` in the order they lie. A window that the
    /// guard hides is painted over exactly where it would take a click, so
    /// what the picture shows is what an input reaches.
    pub fn capture(&self, area: Rect, guard: &dyn Guard) -> Result<Frame, DesktopError> {
        proceed(guard)?;
        let root = self.connection.get_geometry(self.root)?.reply()?;
        let area = area
            .intersection(Rect {
                x: 0,
                y: 0,
                width: root.width.into(),
                height: root.height.into(),
            })
            .ok_or_else(|| DesktopError::Invalid("That area is not on the desktop".into()))?;

        let mut hidden = BTreeSet::new();
        // The pictures stay readable after the server serves others again.
        let layers = self.exclusively(|| self.layers(area, guard, &mut hidden))?;
        let mut pixels = RgbImage::from_pixel(area.width, area.height, BACKGROUND);
        let mut result = Ok(());
        for layer in &layers {
            match layer {
                Layer::Covered(rects) => {
                    for rect in rects {
                        fill(&mut pixels, area, *rect);
                    }
                }
                Layer::Shown {
                    window,
                    pixmap,
                    visible,
                } => {
                    if result.is_ok() {
                        result = self.draw(&mut pixels, area, window, *pixmap, visible);
                    }
                    self.connection.free_pixmap(*pixmap)?;
                }
            }
        }
        self.connection.flush()?;
        result?;
        Ok(Frame {
            area,
            pixels,
            hidden,
        })
    }

    fn layers(
        &self,
        area: Rect,
        guard: &dyn Guard,
        hidden: &mut BTreeSet<String>,
    ) -> Result<Vec<Layer>, DesktopError> {
        let mut layers = Vec::new();
        for window in self.top_levels()? {
            if window.outer.intersection(area).is_none() {
                continue;
            }
            let bounding = self.shape(&window, SK::BOUNDING, area)?;
            let name = match &window.owner {
                Owner::App(app) if guard.access(app) >= Access::View => {
                    let pixmap = self.connection.generate_id()?;
                    if self
                        .connection
                        .composite_name_window_pixmap(window.id, pixmap)?
                        .check()
                        .is_ok()
                    {
                        layers.push(Layer::Shown {
                            window,
                            pixmap,
                            visible: bounding,
                        });
                        continue;
                    }
                    None
                }
                Owner::App(app) => Some(app.name()),
                Owner::WindowManager => None,
                Owner::Unknown => Some("unknown".into()),
            };
            // A compositor's window covers the whole screen but takes input
            // only where it draws something of its own.
            let input = self.shape(&window, SK::INPUT, area)?;
            let covered: Vec<Rect> = bounding
                .iter()
                .flat_map(|rect| input.iter().filter_map(|other| rect.intersection(*other)))
                .collect();
            if !covered.is_empty() {
                hidden.extend(name);
                layers.push(Layer::Covered(covered));
            }
        }
        Ok(layers)
    }

    /// The parts of `window` inside `area`, in desktop coordinates.
    fn shape(&self, window: &TopLevel, kind: SK, area: Rect) -> Result<Vec<Rect>, DesktopError> {
        let rectangles = self
            .connection
            .shape_get_rectangles(window.id, kind)?
            .reply()?
            .rectangles;
        Ok(rectangles
            .into_iter()
            .filter_map(|rect| {
                Rect {
                    x: window.origin.x + i32::from(rect.x),
                    y: window.origin.y + i32::from(rect.y),
                    width: rect.width.into(),
                    height: rect.height.into(),
                }
                .intersection(area)?
                .intersection(window.outer)
            })
            .collect())
    }

    fn draw(
        &self,
        pixels: &mut RgbImage,
        area: Rect,
        window: &TopLevel,
        pixmap: Pixmap,
        visible: &[Rect],
    ) -> Result<(), DesktopError> {
        let Some(part) = window.outer.intersection(area) else {
            return Ok(());
        };
        let corner = |at: i32| i16::try_from(at).unwrap_or(i16::MAX);
        let side = |length: u32| u16::try_from(length).unwrap_or(u16::MAX);
        let shot = self
            .connection
            .get_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                corner(part.x - window.outer.x),
                corner(part.y - window.outer.y),
                side(part.width),
                side(part.height),
                u32::MAX,
            )?
            .reply()?;
        let setup = self.connection.setup();
        let four_bytes = setup
            .pixmap_formats
            .iter()
            .any(|format| format.depth == shot.depth && format.bits_per_pixel == 32);
        if !four_bytes || !matches!(shot.depth, 24 | 32) {
            // Nothing readable: leave no trace of what lies beneath.
            for rect in visible {
                fill(pixels, area, *rect);
            }
            return Ok(());
        }
        let little = setup.image_byte_order == ImageOrder::LSB_FIRST;
        let stride = part.width as usize * 4;
        for rect in visible {
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    let at = (y - part.y) as usize * stride + (x - part.x) as usize * 4;
                    let Some(&[a, b, c, d]) = shot.data.get(at..at + 4) else {
                        continue;
                    };
                    let (color, alpha) = if little {
                        ([c, b, a], d)
                    } else {
                        ([b, c, d], a)
                    };
                    let below = pixel(pixels, area, Point { x, y });
                    // Colors of a window with alpha are already multiplied.
                    let through = if shot.depth == 32 {
                        255 - u16::from(alpha)
                    } else {
                        0
                    };
                    for (below, color) in below.0.iter_mut().zip(color) {
                        let sum = u16::from(color) + u16::from(*below) * through / 255;
                        *below = u8::try_from(sum).unwrap_or(u8::MAX);
                    }
                }
            }
        }
        Ok(())
    }
}

fn pixel(pixels: &mut RgbImage, area: Rect, at: Point) -> &mut Rgb<u8> {
    pixels.get_pixel_mut((at.x - area.x) as u32, (at.y - area.y) as u32)
}

/// Paints `rect`, which lies inside `area`.
fn fill(pixels: &mut RgbImage, area: Rect, rect: Rect) {
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            *pixel(pixels, area, Point { x, y }) = COVERED;
        }
    }
}
