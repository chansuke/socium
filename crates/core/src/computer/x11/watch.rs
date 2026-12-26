//! Notices when the user touches the keyboard or the mouse, telling it apart
//! from the input Socium sends.
use super::DesktopError;
use crate::computer::keys::ESCAPE;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, Window, WindowClass};
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserInput {
    /// The Escape key, whichever window has the focus.
    Escape,
    Other,
}

/// Reports the user's input until it is dropped.
pub struct UserInputWatch {
    control: RustConnection,
    /// Belongs to the watching connection, which ends with it.
    window: Window,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl UserInputWatch {
    /// Calls `report` for each key press, button press and movement of a
    /// device other than the XTEST ones, from a thread of its own.
    /// `lost` is called once when the watching ends, for whatever reason.
    pub fn start(
        display: Option<&str>,
        report: impl Fn(UserInput) + Send + 'static,
        lost: impl FnOnce() + Send + 'static,
    ) -> Result<Self, DesktopError> {
        let (connection, screen) = x11rb::connect(display)?;
        let root = connection.setup().roots[screen].root;
        connection.xinput_xi_query_version(2, 2)?.reply()?;
        let own: Vec<u16> = connection
            .xinput_xi_query_device(xinput::Device::ALL)?
            .reply()?
            .infos
            .into_iter()
            .filter(|device| String::from_utf8_lossy(&device.name).contains("XTEST"))
            .map(|device| device.deviceid)
            .collect();
        let window = connection.generate_id()?;
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )?
            .check()?;
        // Raw events arrive also while another program grabs the keyboard.
        connection
            .xinput_xi_select_events(
                root,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![
                        XIEventMask::RAW_KEY_PRESS
                            | XIEventMask::RAW_BUTTON_PRESS
                            | XIEventMask::RAW_MOTION,
                    ],
                }],
            )?
            .check()?;
        let mut escape = escape_keys(&connection)?;
        let (control, _) = x11rb::connect(display)?;
        let thread = std::thread::Builder::new()
            .name("user-input".into())
            .spawn(move || {
                while let Ok(event) = connection.wait_for_event() {
                    let input = match event {
                        Event::XinputRawKeyPress(key) if !own.contains(&key.sourceid) => {
                            if escape.contains(&key.detail) {
                                UserInput::Escape
                            } else {
                                UserInput::Other
                            }
                        }
                        Event::XinputRawButtonPress(button) if !own.contains(&button.sourceid) => {
                            UserInput::Other
                        }
                        Event::XinputRawMotion(motion) if !own.contains(&motion.sourceid) => {
                            UserInput::Other
                        }
                        Event::MappingNotify(_) => {
                            if let Ok(keys) = escape_keys(&connection) {
                                escape = keys;
                            }
                            continue;
                        }
                        _ => continue,
                    };
                    report(input);
                }
                lost();
            })
            .map_err(|err| DesktopError::Display(err.to_string()))?;
        Ok(Self {
            control,
            window,
            thread: Some(thread),
        })
    }
}

impl Drop for UserInputWatch {
    fn drop(&mut self) {
        // Closes the watching connection, which ends the wait of its thread.
        let ended = self
            .control
            .kill_client(self.window)
            .map_err(|err| err.to_string())
            .and_then(|cookie| cookie.check().map_err(|err| err.to_string()));
        // Without the display both connections are gone, and so is the wait.
        if let Some(thread) = self.thread.take()
            && (ended.is_ok() || thread.is_finished())
        {
            let _ = thread.join();
        }
    }
}

fn escape_keys(connection: &RustConnection) -> Result<Vec<u32>, DesktopError> {
    let (first, last) = (
        connection.setup().min_keycode,
        connection.setup().max_keycode,
    );
    let mapping = connection
        .get_keyboard_mapping(first, last - first + 1)?
        .reply()?;
    let columns = usize::from(mapping.keysyms_per_keycode).max(1);
    Ok((u32::from(first)..)
        .zip(mapping.keysyms.chunks(columns))
        .filter(|(_, symbols)| symbols.contains(&ESCAPE))
        .map(|(code, _)| code)
        .collect())
}
