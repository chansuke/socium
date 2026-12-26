//! Images in tool results (ADR 26): checked and scaled when a tool returns
//! one, kept in a file of the session, and read back when a request is
//! built. The history holds only an [`ImageRef`].
use crate::conversation::{
    ContentBlock, ImageRef, LoadedImages, Message, MessageContent, strip_thinking,
};
use base64::Engine as _;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::io::{self, Cursor};
use std::path::PathBuf;

/// The directory of a session that holds its images.
pub(crate) const IMAGES_DIR_NAME: &str = "images";

/// Longest side sent to a model. Larger images are scaled down: every
/// provider takes this size, also in requests with many images.
const MAX_EDGE: u32 = 2_000;
/// Largest file sent, so its base64 form stays under 5 MB.
const MAX_FILE_BYTES: usize = 3_700_000;
/// Largest encoded image a tool may return.
const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
/// Largest side and memory a decoder may use, against images made to
/// exhaust it.
const MAX_SOURCE_EDGE: u32 = 16_384;
const MAX_DECODER_BYTES: u64 = 512 * 1024 * 1024;

/// Where one session keeps its images.
#[derive(Debug, Clone)]
pub(crate) struct ImageStore {
    dir: PathBuf,
}

impl ImageStore {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Checks, scales and saves an image a tool returned. The error says
    /// why it cannot be shown, for the model to read.
    pub(crate) fn save(&self, source: &[u8]) -> Result<ImageRef, String> {
        let sendable = sendable(source)?;
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &sendable.bytes);
        let name = digest.as_ref()[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        // Named after its content, so the same image is kept once.
        let file = format!("{name}.{}", sendable.format.extensions_str()[0]);
        crate::state::save_state_bytes(&self.dir.join(&file), &sendable.bytes)
            .map_err(|err| format!("it could not be saved: {err}"))?;
        Ok(ImageRef {
            file,
            media_type: sendable.format.to_mime_type().to_string(),
            width: sendable.width,
            height: sendable.height,
            bytes: sendable.bytes.len() as u64,
        })
    }

    fn read(&self, image: &ImageRef) -> io::Result<Vec<u8>> {
        // The name comes from a saved file, which someone may have edited.
        let plain = !image.file.starts_with('.')
            && image
                .file
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.');
        if !plain {
            return Err(io::Error::other("not the name of a saved image"));
        }
        crate::state::read_state_bytes(&self.dir.join(&image.file), MAX_FILE_BYTES as u64)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
}

struct Sendable {
    bytes: Vec<u8>,
    format: ImageFormat,
    width: u32,
    height: u32,
}

/// `source` as every provider takes it: unchanged when it already is, else
/// scaled down and encoded again.
fn sendable(source: &[u8]) -> Result<Sendable, String> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(format!("it is larger than {MAX_SOURCE_BYTES} bytes"));
    }
    let unreadable = |err: &dyn std::fmt::Display| format!("it could not be read: {err}");
    let format = image::guess_format(source)
        .ok()
        .filter(|format| {
            matches!(
                format,
                ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif
            )
        })
        .ok_or("it is not a PNG, JPEG, WebP or GIF image")?;
    let mut reader = ImageReader::with_format(Cursor::new(source), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_SOURCE_EDGE);
    limits.max_alloc = Some(MAX_DECODER_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|err| unreadable(&err))?;

    let fits = decoded.width() <= MAX_EDGE && decoded.height() <= MAX_EDGE;
    // Some providers refuse GIF, and none reads past its first frame.
    if fits && source.len() <= MAX_FILE_BYTES && format != ImageFormat::Gif {
        return Ok(Sendable {
            bytes: source.to_vec(),
            format,
            width: decoded.width(),
            height: decoded.height(),
        });
    }
    let scaled = if fits {
        decoded
    } else {
        decoded.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Triangle)
    };
    let (width, height) = (scaled.width(), scaled.height());
    let encode = |image: &DynamicImage, format| {
        let mut bytes = Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, format)
            .map(|()| bytes.into_inner())
            .map_err(|err| unreadable(&err))
    };
    // PNG keeps text sharp; a photograph may need JPEG to stay small.
    let mut format = ImageFormat::Png;
    let mut bytes = encode(&scaled, format)?;
    if bytes.len() > MAX_FILE_BYTES {
        format = ImageFormat::Jpeg;
        bytes = encode(&DynamicImage::from(scaled.into_rgb8()), format)?;
    }
    if bytes.len() > MAX_FILE_BYTES {
        return Err("it is too large to send even when scaled down".into());
    }
    Ok(Sendable {
        bytes,
        format,
        width,
        height,
    })
}

/// Reads the images of `messages` into `loaded` for a request. Returns the
/// messages to send instead when some image cannot be sent: words replace
/// it. `store` is `None` for a model that reads no images.
///
/// A file that is gone changes what was sent before, and thinking is bound
/// to that, so the thinking after it is left out.
pub(crate) fn load(
    store: Option<&ImageStore>,
    messages: &[Message],
    loaded: &mut LoadedImages,
) -> Option<Vec<Message>> {
    let mut replaced = None::<Vec<Message>>;
    let mut first_missing = None;
    for (index, message) in messages.iter().enumerate() {
        let MessageContent::Blocks(blocks) = &message.content else {
            continue;
        };
        for (at, block) in blocks.iter().enumerate() {
            let ContentBlock::ToolResult { content, .. } = block else {
                continue;
            };
            if content.images().is_empty() {
                continue;
            }
            let mut omitted = Vec::new();
            for image in content.images() {
                let Some(store) = store else {
                    omitted.push((image, "this model does not read images"));
                    continue;
                };
                if loaded.contains(image) {
                    continue;
                }
                match store.read(image) {
                    Ok(bytes) => {
                        loaded.insert(
                            image,
                            base64::engine::general_purpose::STANDARD.encode(bytes),
                        );
                    }
                    Err(_) => {
                        omitted.push((image, "its file is gone"));
                        first_missing.get_or_insert(index);
                    }
                }
            }
            if omitted.is_empty() {
                continue;
            }
            let mut content = content.clone();
            for (image, why) in omitted {
                content.omit_image(image, why);
            }
            let replaced = replaced.get_or_insert_with(|| messages.to_vec());
            if let MessageContent::Blocks(blocks) = &mut replaced[index].content
                && let ContentBlock::ToolResult { content: sent, .. } = &mut blocks[at]
            {
                *sent = content;
            }
        }
    }
    if let (Some(messages), Some(index)) = (&mut replaced, first_missing) {
        strip_thinking(&mut messages[index + 1..]);
    }
    replaced
}

/// Most images, and most bytes of them, a history sends before it is
/// compacted. Providers refuse a request with more: Anthropic takes 100
/// images with a 200k window and 600 with a larger one, and the bytes stay
/// under 32 MB once in base64.
pub(crate) fn over_request_limit(messages: &[Message], context_window: u32) -> bool {
    const MAX_BYTES: u64 = 20_000_000;
    let max_images = if context_window > 200_000 { 400 } else { 80 };
    let (count, bytes) = messages
        .iter()
        .flat_map(Message::images)
        .fold((0usize, 0u64), |(count, bytes), image| {
            (count + 1, bytes.saturating_add(image.bytes))
        });
    count > max_images || bytes > MAX_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{encoded_image, make_temp_dir};

    fn store(root: &std::path::Path) -> ImageStore {
        ImageStore::new(root.join(".socium/sessions/s/images"))
    }

    fn result(content: crate::conversation::ToolContent) -> Message {
        Message::user_blocks(vec![ContentBlock::ToolResult {
            tool_use_id: "t".into(),
            content,
            is_error: None,
        }])
    }

    fn thinking() -> Message {
        Message::assistant_blocks(vec![
            ContentBlock::Thinking {
                thinking: "plan".into(),
                signature: "sig".into(),
            },
            ContentBlock::Text { text: "ok".into() },
        ])
    }

    #[test]
    fn an_image_that_fits_is_kept_byte_for_byte_and_only_once() {
        let temp = make_temp_dir("images-keep");
        let store = store(temp.path());
        let png = encoded_image(40, 30, ImageFormat::Png);

        let saved = store.save(&png).unwrap();

        assert_eq!(
            (saved.width, saved.height, saved.media_type.as_str()),
            (40, 30, "image/png")
        );
        assert_eq!(saved.bytes, png.len() as u64);
        assert_eq!(store.read(&saved).unwrap(), png);
        assert_eq!(store.save(&png).unwrap(), saved);
        assert_eq!(std::fs::read_dir(&store.dir).unwrap().count(), 1);
    }

    #[test]
    fn a_large_image_is_scaled_and_a_gif_becomes_a_png() {
        let temp = make_temp_dir("images-scale");
        let store = store(temp.path());

        let large = store
            .save(&encoded_image(4_000, 1_000, ImageFormat::Png))
            .unwrap();
        assert_eq!((large.width, large.height), (2_000, 500));
        let reread = image::load_from_memory(&store.read(&large).unwrap()).unwrap();
        assert_eq!((reread.width(), reread.height()), (2_000, 500));

        let gif = store.save(&encoded_image(8, 8, ImageFormat::Gif)).unwrap();
        assert_eq!(gif.media_type, "image/png");
    }

    #[test]
    fn what_is_not_a_whole_supported_image_is_refused() {
        let temp = make_temp_dir("images-refuse");
        let store = store(temp.path());
        let png = encoded_image(40, 30, ImageFormat::Png);

        for bytes in [&b"hello"[..], b"\x89PNG\r\n\x1a\n", &png[..png.len() / 2]] {
            assert!(store.save(bytes).is_err(), "{} bytes", bytes.len());
        }
        let wide = encoded_image(MAX_SOURCE_EDGE + 1, 1, ImageFormat::Png);
        assert!(store.save(&wide).is_err());
        assert!(!store.dir.exists());
    }

    #[test]
    fn a_saved_name_cannot_lead_out_of_the_directory() {
        let temp = make_temp_dir("images-name");
        let store = store(temp.path());
        let mut saved = store.save(&encoded_image(4, 4, ImageFormat::Png)).unwrap();
        std::fs::write(store.dir.join("../secret"), "x").unwrap();
        for name in ["../secret", "/etc/passwd", "..", ""] {
            saved.file = name.into();
            assert!(store.read(&saved).is_err(), "{name}");
        }
    }

    #[test]
    fn images_load_for_a_model_that_reads_them_and_become_words_for_others() {
        let temp = make_temp_dir("images-load");
        let store = store(temp.path());
        let image = store.save(&encoded_image(4, 4, ImageFormat::Png)).unwrap();
        let messages = [
            result(crate::conversation::ToolContent::with_images(
                "a chart".into(),
                vec![image.clone()],
            )),
            thinking(),
        ];

        let mut loaded = LoadedImages::default();
        assert_eq!(load(Some(&store), &messages, &mut loaded), None);
        assert!(loaded.contains(&image));

        // The model that wrote the thinking always saw the words.
        let sent = load(None, &messages, &mut LoadedImages::default()).unwrap();
        assert_eq!(sent[0].images().count(), 0);
        let text = serde_json::to_string(&sent[0]).unwrap();
        assert!(text.contains("does not read images"), "{text}");
        assert_eq!(sent[1], thinking());

        // A file that is gone changes the prefix the thinking is bound to.
        std::fs::remove_file(store.dir.join(&image.file)).unwrap();
        let sent = load(Some(&store), &messages, &mut LoadedImages::default()).unwrap();
        let text = serde_json::to_string(&sent).unwrap();
        assert!(text.contains("its file is gone"), "{text}");
        assert!(!text.contains("\"thinking\""), "{text}");
    }

    #[test]
    fn the_request_limit_counts_images_and_their_bytes() {
        let image = |bytes| ImageRef {
            file: "a.png".into(),
            media_type: "image/png".into(),
            width: 10,
            height: 10,
            bytes,
        };
        let history = |count: usize, bytes| {
            vec![
                result(crate::conversation::ToolContent::with_images(
                    String::new(),
                    vec![image(bytes)]
                ));
                count
            ]
        };
        assert!(!over_request_limit(&history(80, 1), 200_000));
        assert!(over_request_limit(&history(81, 1), 200_000));
        assert!(!over_request_limit(&history(81, 1), 1_000_000));
        assert!(over_request_limit(&history(6, 3_600_000), 1_000_000));
    }
}
