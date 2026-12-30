//! Frames that show another site inside a page of the web (ADR 27). Leave to
//! use the page is no leave to use them, so they are painted over in
//! pictures, and input does not go to them.
use super::Driver;
use crate::tool_error::ToolError;
use image::{ImageFormat, Rgb, RgbImage};
use serde_json::{Value, json};
use std::io::Cursor;

const COVER: Rgb<u8> = Rgb([128, 128, 128]);

/// Left, top, right and bottom, in pixels of the viewport.
pub(super) type Area = [f64; 4];

/// A frame of another site, by the element that holds it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Foreign {
    pub(super) owner: i64,
    pub(super) area: Option<Area>,
}

impl Driver<'_> {
    /// The frames in a tab that are of another origin than its page. An
    /// error when one cannot be placed, so nothing is shown by mistake.
    pub(super) fn foreign_frames(&self, session: &str) -> Result<Vec<Foreign>, ToolError> {
        let tree = self.send(Some(session), "Page.getFrameTree", json!({}))?;
        let mut ids = foreign_in(&tree["frameTree"]);
        // Those of another site run in a process of their own and are not in
        // the tree. One inside another is covered with it.
        ids.extend(self.world().lock().frames_of(session));
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // Chrome names elements only after the document was asked for.
        self.send(Some(session), "DOM.getDocument", json!({"depth": 0}))?;
        let mut found = Vec::new();
        for id in ids {
            let owner = self.send(Some(session), "DOM.getFrameOwner", json!({"frameId": id}));
            let owner = match owner {
                Ok(owner) => owner["backendNodeId"].as_i64(),
                // It went away meanwhile.
                Err(_) if !self.has_frame(session, &id)? => continue,
                Err(err) => return Err(err),
            };
            let owner = owner.ok_or("A frame of the page could not be placed")?;
            // One that is not displayed has no place.
            let area = self
                .send(
                    Some(session),
                    "DOM.getContentQuads",
                    json!({"backendNodeId": owner}),
                )
                .ok()
                .and_then(|quads| around(&quads["quads"]));
            found.push(Foreign { owner, area });
        }
        Ok(found)
    }

    fn has_frame(&self, session: &str, id: &str) -> Result<bool, ToolError> {
        if self
            .world()
            .lock()
            .frames_of(session)
            .iter()
            .any(|frame| frame == id)
        {
            return Ok(true);
        }
        let tree = self.send(Some(session), "Page.getFrameTree", json!({}))?;
        Ok(foreign_in(&tree["frameTree"])
            .iter()
            .any(|frame| frame == id))
    }
}

/// The IDs of the outermost frames in `tree` of another origin than its top.
/// A frame without one of its own, such as `srcdoc`, belongs to its parent.
pub(super) fn foreign_in(tree: &Value) -> Vec<String> {
    let own = tree["frame"]["securityOrigin"].as_str().unwrap_or_default();
    let mut found = Vec::new();
    let mut waiting: Vec<&Value> = children(tree).collect();
    while let Some(frame) = waiting.pop() {
        let url = frame["frame"]["url"].as_str().unwrap_or_default();
        let origin = frame["frame"]["securityOrigin"]
            .as_str()
            .unwrap_or_default();
        if origin == own || url.is_empty() || url.starts_with("about:") {
            waiting.extend(children(frame));
        } else {
            found.extend(frame["frame"]["id"].as_str().map(String::from));
        }
    }
    found
}

fn children(tree: &Value) -> impl Iterator<Item = &Value> {
    tree["childFrames"].as_array().into_iter().flatten()
}

/// The smallest area with every corner of `quads`.
fn around(quads: &Value) -> Option<Area> {
    let corners: Vec<f64> = quads
        .as_array()?
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_f64)
        .collect();
    let edge = |axis: usize, pick: fn(f64, f64) -> f64| {
        corners.iter().skip(axis).step_by(2).copied().reduce(pick)
    };
    Some([
        edge(0, f64::min)?,
        edge(1, f64::min)?,
        edge(0, f64::max)?,
        edge(1, f64::max)?,
    ])
}

/// `png`, whose left top corner is at `origin` of the viewport and which has
/// `scale` pixels for each of it, with `areas` painted over.
pub(super) fn cover(
    png: &[u8],
    areas: &[Area],
    origin: (f64, f64),
    scale: f64,
) -> Result<Vec<u8>, ToolError> {
    let failed = |err: image::ImageError| format!("The screenshot could not be read: {err}");
    let mut picture: RgbImage = image::load_from_memory_with_format(png, ImageFormat::Png)
        .map_err(failed)?
        .into_rgb8();
    let (width, height) = picture.dimensions();
    // Outwards to whole pixels, and one more for smoothed edges.
    let from = |at: f64, start: f64| ((at - start) * scale).floor() - 1.0;
    let to = |at: f64, start: f64| ((at - start) * scale).ceil() + 1.0;
    let within = |at: f64, most: u32| at.clamp(0.0, f64::from(most)) as u32;
    for [left, top, right, bottom] in areas {
        for y in within(from(*top, origin.1), height)..within(to(*bottom, origin.1), height) {
            for x in within(from(*left, origin.0), width)..within(to(*right, origin.0), width) {
                picture.put_pixel(x, y, COVER);
            }
        }
    }
    let mut bytes = Cursor::new(Vec::new());
    picture
        .write_to(&mut bytes, ImageFormat::Png)
        .map_err(failed)?;
    Ok(bytes.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_outermost_frames_of_other_origins_are_foreign() {
        let frame = |id: &str, url: &str, origin: &str, inner: Value| json!({"frame": {"id": id, "url": url, "securityOrigin": origin}, "childFrames": inner});
        let (own, other) = ("https://a.test", "https://b.a.test");
        let tree = frame(
            "top",
            "https://a.test/",
            own,
            json!([
                frame(
                    "same",
                    "https://a.test/x",
                    own,
                    json!([frame("deep", "https://b.a.test/", other, json!([]))])
                ),
                frame("srcdoc", "about:srcdoc", "://", json!([])),
                frame(
                    "other",
                    "https://b.a.test/",
                    other,
                    json!([frame("inner", "https://a.test/", own, json!([]))])
                ),
                frame("sandboxed", "https://a.test/y", "://", json!([])),
            ]),
        );
        let mut found = foreign_in(&tree);
        found.sort();
        assert_eq!(found, ["deep", "other", "sandboxed"]);
    }

    #[test]
    fn a_covered_area_shows_nothing_and_the_rest_stays() {
        let mut bytes = Cursor::new(Vec::new());
        RgbImage::from_pixel(40, 20, Rgb([255, 0, 0]))
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        let read = |areas: &[Area], origin, scale| {
            let png = cover(bytes.get_ref(), areas, origin, scale).unwrap();
            image::load_from_memory(&png).unwrap().into_rgb8()
        };
        let plain = read(&[[10.0, 5.0, 20.0, 15.0]], (0.0, 0.0), 1.0);
        assert_eq!(*plain.get_pixel(10, 5), COVER);
        assert_eq!(*plain.get_pixel(19, 14), COVER);
        assert_eq!(*plain.get_pixel(8, 5), Rgb([255, 0, 0]));
        assert_eq!(*plain.get_pixel(22, 14), Rgb([255, 0, 0]));
        // A zoomed picture of the part from (10, 5) on, twice as large.
        let zoomed = read(&[[15.0, 5.0, 100.0, 9.0]], (10.0, 5.0), 2.0);
        assert_eq!(*zoomed.get_pixel(10, 0), COVER);
        assert_eq!(*zoomed.get_pixel(39, 7), COVER);
        assert_eq!(*zoomed.get_pixel(8, 0), Rgb([255, 0, 0]));
        assert_eq!(*zoomed.get_pixel(20, 10), Rgb([255, 0, 0]));
        // One that lies outside changes nothing.
        let outside = read(&[[-50.0, -50.0, -5.0, -5.0]], (0.0, 0.0), 1.0);
        assert_eq!(*outside.get_pixel(0, 0), Rgb([255, 0, 0]));
    }

    #[test]
    fn a_turned_frame_is_covered_whole() {
        let quads = json!([[10, 0, 20, 10, 10, 20, 0, 10]]);
        assert_eq!(around(&quads), Some([0.0, 0.0, 20.0, 20.0]));
        assert_eq!(around(&json!([])), None);
    }
}
