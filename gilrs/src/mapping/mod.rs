// Copyright 2016-2018 Mateusz Sieczko and other GilRs Developers
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.
#![cfg_attr(target_os = "windows", allow(dead_code))]

mod parser;

use crate::ev::{self, Axis, AxisOrBtn, Button};
use crate::utils::PATH_SEPARATOR;
use gilrs_core::native_ev_codes as nec;
use gilrs_core::EvCode;

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fmt::{Display, Formatter, Result as FmtResult, Write as _};

use fnv::FnvHashMap;
use uuid::Uuid;
use vec_map::VecMap;

use self::parser::{Error as ParserError, ErrorKind as ParserErrorKind, Parser, Token};

/// Platform name used by SDL mappings
#[cfg(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd"))]
const SDL_PLATFORM_NAME: &str = "Linux";
#[cfg(target_os = "macos")]
const SDL_PLATFORM_NAME: &str = "Mac OS X";
#[cfg(target_os = "windows")]
const SDL_PLATFORM_NAME: &str = "Windows";
#[cfg(all(
    not(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd")),
    not(target_os = "macos"),
    not(target_os = "windows")
))]
const SDL_PLATFORM_NAME: &str = "Unknown";

/// What a pad the database has no line for reads as: each native code the backend names, and the
/// control it is taken to be.
///
/// Where a pad has two elements whose rows name one control, the earlier row wins and the later
/// element stays unmapped: two elements read as one control would merge. The buttons come first
/// because a button the backend calls a trigger is one (on IOKit, buttons 7 and 8 of the
/// DirectInput layout most unlisted pads have), while the axis it calls that trigger often is
/// not (Z and Rz, that layout's right stick; on WGI, raw axes 3 and 4).
const DEFAULT_TABLE: &[(EvCode, AxisOrBtn)] = &[
    (nec::BTN_SOUTH, AxisOrBtn::Btn(Button::South)),
    (nec::BTN_EAST, AxisOrBtn::Btn(Button::East)),
    (nec::BTN_C, AxisOrBtn::Btn(Button::C)),
    (nec::BTN_NORTH, AxisOrBtn::Btn(Button::North)),
    (nec::BTN_WEST, AxisOrBtn::Btn(Button::West)),
    (nec::BTN_Z, AxisOrBtn::Btn(Button::Z)),
    (nec::BTN_LT, AxisOrBtn::Btn(Button::LeftTrigger)),
    (nec::BTN_RT, AxisOrBtn::Btn(Button::RightTrigger)),
    (nec::BTN_LT2, AxisOrBtn::Btn(Button::LeftTrigger2)),
    (nec::BTN_RT2, AxisOrBtn::Btn(Button::RightTrigger2)),
    (nec::BTN_SELECT, AxisOrBtn::Btn(Button::Select)),
    (nec::BTN_START, AxisOrBtn::Btn(Button::Start)),
    (nec::BTN_MODE, AxisOrBtn::Btn(Button::Mode)),
    (nec::BTN_LTHUMB, AxisOrBtn::Btn(Button::LeftThumb)),
    (nec::BTN_RTHUMB, AxisOrBtn::Btn(Button::RightThumb)),
    (nec::BTN_DPAD_UP, AxisOrBtn::Btn(Button::DPadUp)),
    (nec::BTN_DPAD_DOWN, AxisOrBtn::Btn(Button::DPadDown)),
    (nec::BTN_DPAD_LEFT, AxisOrBtn::Btn(Button::DPadLeft)),
    (nec::BTN_DPAD_RIGHT, AxisOrBtn::Btn(Button::DPadRight)),
    (nec::AXIS_LT, AxisOrBtn::Btn(Button::LeftTrigger)),
    (nec::AXIS_RT, AxisOrBtn::Btn(Button::RightTrigger)),
    (nec::AXIS_LT2, AxisOrBtn::Btn(Button::LeftTrigger2)),
    (nec::AXIS_RT2, AxisOrBtn::Btn(Button::RightTrigger2)),
    (nec::AXIS_LSTICKX, AxisOrBtn::Axis(Axis::LeftStickX)),
    (nec::AXIS_LSTICKY, AxisOrBtn::Axis(Axis::LeftStickY)),
    (nec::AXIS_LEFTZ, AxisOrBtn::Axis(Axis::LeftZ)),
    (nec::AXIS_RSTICKX, AxisOrBtn::Axis(Axis::RightStickX)),
    (nec::AXIS_RSTICKY, AxisOrBtn::Axis(Axis::RightStickY)),
    (nec::AXIS_RIGHTZ, AxisOrBtn::Axis(Axis::RightZ)),
    (nec::AXIS_DPADX, AxisOrBtn::Axis(Axis::DPadX)),
    (nec::AXIS_DPADY, AxisOrBtn::Axis(Axis::DPadY)),
];

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
/// Store mappings from one `EvCode` (`u16`) to another.
///
/// This struct is internal, `MappingData` is exported in public interface as `Mapping`.
pub struct Mapping {
    mappings: FnvHashMap<EvCode, AxisOrBtn>,
    /// The axes an SDL line marks inverted (`a1~`), whose value [`Mapping::is_inverted`] says to
    /// negate.
    inverted: Vec<EvCode>,
    name: String,
    default: bool,
    hats_mapped: u8,
}

impl Mapping {
    pub fn new() -> Self {
        Mapping {
            mappings: FnvHashMap::default(),
            inverted: Vec::new(),
            name: String::new(),
            default: false,
            hats_mapped: 0,
        }
    }

    pub fn default(gamepad: &gilrs_core::Gamepad) -> Self {
        Self::default_for(gamepad.buttons(), gamepad.axes())
    }

    /// The [`DEFAULT_TABLE`] filtered to the elements this pad has. A code can sit in two rows as
    /// well as a control can — on IOKit `AXIS_LT`, `AXIS_RT`, `AXIS_LEFTZ` and `AXIS_RIGHTZ` are
    /// all usage 0 — so each code is taken once too.
    fn default_for(buttons: &[EvCode], axes: &[EvCode]) -> Self {
        let mut mappings = FnvHashMap::default();
        for &(code, target) in DEFAULT_TABLE {
            let present = buttons.contains(&code) || axes.contains(&code);
            if present && !mappings.contains_key(&code) && !mappings.values().any(|&t| t == target)
            {
                mappings.insert(code, target);
            }
        }

        Mapping {
            mappings,
            inverted: Vec::new(),
            name: String::new(),
            default: true,
            hats_mapped: 0,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn from_data(
        data: &MappingData,
        buttons: &[EvCode],
        axes: &[EvCode],
        name: &str,
        uuid: Uuid,
    ) -> Result<(Self, String), MappingError> {
        use crate::constants::*;

        if !Self::is_name_valid(name) {
            return Err(MappingError::InvalidName);
        }

        let mut mappings = FnvHashMap::default();
        let mut sdl_mappings = format!("{},{},", uuid.as_simple(), name);

        {
            let mut add_button = |ident, ev_code, mapped_btn| {
                Self::add_button(
                    ident,
                    ev_code,
                    mapped_btn,
                    buttons,
                    &mut sdl_mappings,
                    &mut mappings,
                )
            };

            for (button, &ev_code) in &data.buttons {
                match button as u16 {
                    BTN_SOUTH => add_button("a", ev_code, Button::South)?,
                    BTN_EAST => add_button("b", ev_code, Button::East)?,
                    BTN_WEST => add_button("x", ev_code, Button::West)?,
                    BTN_NORTH => add_button("y", ev_code, Button::North)?,
                    BTN_LT => add_button("leftshoulder", ev_code, Button::LeftTrigger)?,
                    BTN_RT => add_button("rightshoulder", ev_code, Button::RightTrigger)?,
                    BTN_LT2 => add_button("lefttrigger", ev_code, Button::LeftTrigger2)?,
                    BTN_RT2 => add_button("righttrigger", ev_code, Button::RightTrigger2)?,
                    BTN_SELECT => add_button("back", ev_code, Button::Select)?,
                    BTN_START => add_button("start", ev_code, Button::Start)?,
                    BTN_MODE => add_button("guide", ev_code, Button::Mode)?,
                    BTN_LTHUMB => add_button("leftstick", ev_code, Button::LeftThumb)?,
                    BTN_RTHUMB => add_button("rightstick", ev_code, Button::RightThumb)?,
                    BTN_DPAD_UP => add_button("dpup", ev_code, Button::DPadUp)?,
                    BTN_DPAD_DOWN => add_button("dpdown", ev_code, Button::DPadDown)?,
                    BTN_DPAD_LEFT => add_button("dpleft", ev_code, Button::DPadLeft)?,
                    BTN_DPAD_RIGHT => add_button("dpright", ev_code, Button::DPadRight)?,
                    BTN_C => add_button("c", ev_code, Button::C)?,
                    BTN_Z => add_button("z", ev_code, Button::Z)?,
                    BTN_UNKNOWN => return Err(MappingError::UnknownElement),
                    _ => unreachable!(),
                }
            }
        }

        {
            let mut add_axis = |ident, ev_code, mapped_axis| {
                Self::add_axis(
                    ident,
                    ev_code,
                    mapped_axis,
                    axes,
                    &mut sdl_mappings,
                    &mut mappings,
                )
            };

            for (axis, &ev_code) in &data.axes {
                match axis as u16 {
                    AXIS_LSTICKX => add_axis("leftx", ev_code, Axis::LeftStickX)?,
                    AXIS_LSTICKY => add_axis("lefty", ev_code, Axis::LeftStickY)?,
                    AXIS_RSTICKX => add_axis("rightx", ev_code, Axis::RightStickX)?,
                    AXIS_RSTICKY => add_axis("righty", ev_code, Axis::RightStickY)?,
                    AXIS_LEFTZ => add_axis("leftz", ev_code, Axis::LeftZ)?,
                    AXIS_RIGHTZ => add_axis("rightz", ev_code, Axis::RightZ)?,
                    AXIS_UNKNOWN => return Err(MappingError::UnknownElement),
                    _ => unreachable!(),
                }
            }
        }

        let mapping = Mapping {
            mappings,
            inverted: Vec::new(),
            name: name.to_owned(),
            default: false,
            hats_mapped: 0,
        };

        Ok((mapping, sdl_mappings))
    }

    pub fn parse_sdl_mapping(
        line: &str,
        buttons: &[EvCode],
        axes: &[EvCode],
    ) -> Result<Self, ParseSdlMappingError> {
        let mut mapping = Mapping::new();
        let mut parser = Parser::new(line);

        let mut uuid: Option<Uuid> = None;
        while let Some(token) = parser.next_token() {
            if let Err(ref e) = token {
                if e.kind() == &ParserErrorKind::EmptyValue {
                    continue;
                }
            }

            let token = token?;

            match token {
                Token::Platform(platform) => {
                    if platform != SDL_PLATFORM_NAME {
                        warn!("Mappings for different platform – {}", platform);
                    }
                }
                Token::Uuid(v) => uuid = Some(v),

                Token::Name(name) => mapping.name = name.to_owned(),
                Token::AxisMapping {
                    from, to, inverted, ..
                } => {
                    let axis = axes.get(from as usize).cloned();
                    if let Some(axis) = axis {
                        mapping.mappings.insert(axis, to);
                        // A later token for the same element replaces its inversion too.
                        mapping.inverted.retain(|&c| c != axis);
                        if inverted {
                            mapping.inverted.push(axis);
                        }
                    } else {
                        warn!(
                            "SDL-mapping {} {}: Unknown axis a{}",
                            uuid.unwrap(),
                            mapping.name,
                            from
                        )
                    }
                }
                Token::ButtonMapping { from, to, .. } => {
                    let btn = buttons.get(from as usize).cloned();

                    if let Some(btn) = btn {
                        mapping.mappings.insert(btn, to);
                    } else {
                        warn!(
                            "SDL-mapping {} {}: Unknown button b{}",
                            uuid.unwrap(),
                            mapping.name,
                            from
                        )
                    }
                }
                Token::HatMapping {
                    hat, direction, to, ..
                } => {
                    if hat != 0 {
                        warn!(
                            "Hat mappings are only supported for dpads (requested to map hat \
                             {}.{} to {:?}",
                            hat, direction, to
                        );
                    } else {
                        // We  don't have anything like "hat" in gilrs, so let's jus assume that
                        // user want to map dpad axes.
                        //
                        // We have to add mappings for axes AND buttons, because axis_dpad_to_button
                        // filter may transform event to button event, under `Button::hat_code`.
                        let (from_axis, from_btn) = match direction {
                            1 => (nec::AXIS_DPADY, Button::DPadUp),
                            4 => (nec::AXIS_DPADY, Button::DPadDown),
                            2 => (nec::AXIS_DPADX, Button::DPadRight),
                            8 => (nec::AXIS_DPADX, Button::DPadLeft),
                            0 => continue, // FIXME: I have no idea what 0 means here
                            _ => return Err(ParseSdlMappingError::UnknownHatDirection),
                        };

                        if to.is_button() {
                            match to {
                                AxisOrBtn::Btn(Button::DPadLeft | Button::DPadRight) => {
                                    mapping
                                        .mappings
                                        .insert(from_axis, AxisOrBtn::Axis(Axis::DPadX));
                                }
                                AxisOrBtn::Btn(Button::DPadUp | Button::DPadDown) => {
                                    mapping
                                        .mappings
                                        .insert(from_axis, AxisOrBtn::Axis(Axis::DPadY));
                                }
                                _ => (),
                            }
                            let from_btn = from_btn.hat_code().expect("a d-pad direction");
                            mapping.mappings.insert(from_btn.0, to);
                        } else {
                            mapping.mappings.insert(from_axis, to);
                        }

                        mapping.hats_mapped |= direction as u8;
                    }
                }
            }
        }

        Ok(mapping)
    }

    fn add_button(
        ident: &str,
        ev_code: EvCode,
        mapped_btn: Button,
        buttons: &[EvCode],
        sdl_mappings: &mut String,
        mappings: &mut FnvHashMap<EvCode, AxisOrBtn>,
    ) -> Result<(), MappingError> {
        let n_btn = buttons
            .iter()
            .position(|&x| x == ev_code)
            .ok_or(MappingError::InvalidCode(ev::Code(ev_code)))?;
        let _ = write!(sdl_mappings, "{}:b{},", ident, n_btn);
        mappings.insert(ev_code, AxisOrBtn::Btn(mapped_btn));
        Ok(())
    }

    fn add_axis(
        ident: &str,
        ev_code: EvCode,
        mapped_axis: Axis,
        axes: &[EvCode],
        sdl_mappings: &mut String,
        mappings: &mut FnvHashMap<EvCode, AxisOrBtn>,
    ) -> Result<(), MappingError> {
        let n_axis = axes
            .iter()
            .position(|&x| x == ev_code)
            .ok_or(MappingError::InvalidCode(ev::Code(ev_code)))?;
        let _ = write!(sdl_mappings, "{}:a{},", ident, n_axis);
        mappings.insert(ev_code, AxisOrBtn::Axis(mapped_axis));
        Ok(())
    }

    fn is_name_valid(name: &str) -> bool {
        !name.chars().any(|x| x == ',')
    }

    pub fn map(&self, code: &EvCode) -> Option<AxisOrBtn> {
        self.mappings.get(code).cloned()
    }

    /// Whether the SDL line marks `code` inverted (`a1~`): the pad reports that axis the other
    /// way round from the convention, so its value is negated.
    pub fn is_inverted(&self, code: &EvCode) -> bool {
        self.inverted.contains(code)
    }

    pub fn map_rev(&self, el: &AxisOrBtn) -> Option<EvCode> {
        self.mappings.iter().find(|x| x.1 == el).map(|x| *x.0)
    }

    /// The code `Gamepad::is_pressed` reads `btn`'s state by: the one this mapping gives it, else
    /// [`Button::to_nec`].
    pub fn state_code(&self, btn: Button) -> Option<EvCode> {
        self.map_rev(&AxisOrBtn::Btn(btn))
            .or_else(|| btn.to_nec().map(|code| code.0))
    }

    pub fn is_default(&self) -> bool {
        self.default
    }

    /// Return bit field with mapped hats. Only for mappings created from SDL format this function
    /// can return non-zero value.
    pub fn hats_mapped(&self) -> u8 {
        self.hats_mapped
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ParseSdlMappingError {
    UnknownHatDirection,
    ParseError(ParserError),
}

impl From<ParserError> for ParseSdlMappingError {
    fn from(f: ParserError) -> Self {
        ParseSdlMappingError::ParseError(f)
    }
}

impl Error for ParseSdlMappingError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        if let ParseSdlMappingError::ParseError(ref err) = self {
            Some(err)
        } else {
            None
        }
    }
}

impl Display for ParseSdlMappingError {
    fn fmt(&self, fmt: &mut Formatter<'_>) -> FmtResult {
        match self {
            ParseSdlMappingError::UnknownHatDirection => {
                fmt.write_str("hat direction wasn't 1, 2, 4 or 8")
            }
            ParseSdlMappingError::ParseError(_) => fmt.write_str("parsing error"),
        }
    }
}

/// SDL mapping lines by device GUID, looked up the way SDL's `SDL_PrivateGetGamepadMappingForGUID`
/// looks them up: the exact GUID, and failing that — for a GUID that names a vendor and a product —
/// the first line inserted whose GUID matches with both versions masked out.
#[derive(Debug)]
pub struct MappingDb {
    mappings: HashMap<Uuid, String>,
    /// Each version-masked GUID, and the first GUID inserted that masks to it.
    first_by_versionless: HashMap<Uuid, Uuid>,
}

impl MappingDb {
    pub fn new() -> Self {
        MappingDb {
            mappings: HashMap::new(),
            first_by_versionless: HashMap::new(),
        }
    }

    pub fn add_included_mappings(&mut self) {
        self.insert(include_str!(concat!(
            env!("OUT_DIR"),
            PATH_SEPARATOR!(),
            "gamecontrollerdb.txt"
        )));
    }

    pub fn add_env_mappings(&mut self) {
        if let Ok(mapping) = env::var("SDL_GAMECONTROLLERCONFIG") {
            info!("Loading mapping from ENV: {}", mapping);
            self.insert(&mapping);
        }
    }

    pub fn insert(&mut self, s: &str) {
        for mapping in s.lines() {
            let pat = "platform:";
            if let Some(offset) = mapping.find(pat).map(|o| o + pat.len()) {
                let s = &mapping[offset..];
                let end = s.find(',').unwrap_or(s.len());

                if &s[..end] != SDL_PLATFORM_NAME {
                    continue;
                }
            }

            let Some(uuid) = mapping
                .split(',')
                .next()
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                continue;
            };
            // A re-inserted GUID's line is replaced where it stands, so it keeps its precedence.
            if self.mappings.insert(uuid, mapping.to_owned()).is_none() {
                self.first_by_versionless
                    .entry(without_version(uuid))
                    .or_insert(uuid);
            }
        }
    }

    pub fn get(&self, uuid: Uuid) -> Option<&str> {
        self.mappings
            .get(&uuid)
            .or_else(|| {
                if !uses_version(uuid) {
                    return None;
                }
                let first = self.first_by_versionless.get(&without_version(uuid))?;
                self.mappings.get(first)
            })
            .map(String::as_ref)
    }

    pub fn len(&self) -> usize {
        self.mappings.len()
    }
}

/// `guid` with its version field — bytes 12 and 13 of SDL's GUID layout — zeroed.
fn without_version(guid: Uuid) -> Uuid {
    let mut bytes = *guid.as_bytes();
    bytes[12..14].fill(0);
    Uuid::from_bytes(bytes)
}

/// Whether SDL treats `guid`'s version field as a version, and so may ignore it to find a line
/// (`SDL_JoystickGUIDUsesVersion`): a GUID in the standard form (bus below 0x20 or virtual, zero
/// words beside the vendor and the product) that names both, and is not an MFi GUID — byte 14
/// `'m'` — whose version field holds a button-capability mask instead.
fn uses_version(guid: Uuid) -> bool {
    let b = guid.as_bytes();
    let word = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let bus = word(0);
    let standard = (bus < 0x20 || bus == 0xff) && word(6) == 0 && word(10) == 0;
    standard && word(4) != 0 && word(8) != 0 && b[14] != b'm'
}

/// Stores data used to map gamepad buttons and axes.
///
/// After you add all mappings, use
/// [`Gamepad::set_mapping(…)`](struct.Gamepad.html#method.set_mapping) to change mapping of
/// existing gamepad.
///
/// See `examples/mapping.rs` for more detailed example.
#[derive(Debug, Clone, Default)]
// Re-exported as Mapping
pub struct MappingData {
    buttons: VecMap<EvCode>,
    axes: VecMap<EvCode>,
}

impl MappingData {
    /// Creates new `Mapping`.
    pub fn new() -> Self {
        MappingData {
            buttons: VecMap::with_capacity(18),
            axes: VecMap::with_capacity(11),
        }
    }

    /// Returns `EvCode` associated with button index.
    pub fn button(&self, idx: Button) -> Option<ev::Code> {
        self.buttons.get(idx as usize).cloned().map(ev::Code)
    }

    /// Returns `EvCode` associated with axis index.
    pub fn axis(&self, idx: Axis) -> Option<ev::Code> {
        self.axes.get(idx as usize).cloned().map(ev::Code)
    }

    /// Inserts new button mapping.
    pub fn insert_btn(&mut self, from: ev::Code, to: Button) -> Option<ev::Code> {
        self.buttons.insert(to as usize, from.0).map(ev::Code)
    }

    /// Inserts new axis mapping.
    pub fn insert_axis(&mut self, from: ev::Code, to: Axis) -> Option<ev::Code> {
        self.axes.insert(to as usize, from.0).map(ev::Code)
    }

    /// Removes button and returns associated `NativEvCode`.
    pub fn remove_button(&mut self, idx: Button) -> Option<ev::Code> {
        self.buttons.remove(idx as usize).map(ev::Code)
    }

    /// Removes axis and returns associated `NativEvCode`.
    pub fn remove_axis(&mut self, idx: Axis) -> Option<ev::Code> {
        self.axes.remove(idx as usize).map(ev::Code)
    }
}

/// The error type for functions related to gamepad mapping.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MappingError {
    /// Gamepad does not have element referenced by `EvCode`.
    InvalidCode(ev::Code),
    /// Name contains comma (',').
    InvalidName,
    /// This function is not implemented for current platform.
    NotImplemented,
    /// Gamepad is not connected.
    NotConnected,
    /// Same gamepad element is referenced by axis and button.
    DuplicatedEntry,
    /// `Mapping` with `Button::Unknown` or `Axis::Unknown`.
    UnknownElement,
    /// `Mapping` have button or axis that are not present in SDL2.
    NotSdl2Compatible,
}

impl Error for MappingError {}

impl Display for MappingError {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let sbuf;
        let s = match self {
            MappingError::InvalidCode(code) => {
                sbuf = format!("gamepad does not have element with {}", code);
                sbuf.as_ref()
            }
            MappingError::InvalidName => "name can not contain comma",
            MappingError::NotImplemented => {
                "current platform does not implement setting custom mappings"
            }
            MappingError::NotConnected => "gamepad is not connected",
            MappingError::DuplicatedEntry => {
                "same gamepad element is referenced by axis and button"
            }
            MappingError::UnknownElement => "Button::Unknown and Axis::Unknown are not allowed",
            MappingError::NotSdl2Compatible => "one of buttons or axes is not compatible with SDL2",
        };

        f.write_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ev::{Axis, Button};
    use gilrs_core::native_ev_codes as nec;
    use gilrs_core::EvCode;
    use uuid::Uuid;
    // Do not include platform, mapping from (with UUID modified)
    // https://github.com/gabomdq/SDL_GameControllerDB/blob/master/gamecontrollerdb.txt
    const TEST_STR: &str = "03000000260900008888000000010001,GameCube {WiseGroup USB \
                            box},a:b0,b:b2,y:b3,x:b1,start:b7,rightshoulder:b6,dpup:h0.1,dpleft:\
                            h0.8,dpdown:h0.4,dpright:h0.2,leftx:a0,lefty:a1,rightx:a2,righty:a3,\
                            lefttrigger:a4,righttrigger:a5,";

    const BUTTONS: [EvCode; 15] = [
        nec::BTN_SOUTH,
        nec::BTN_EAST,
        nec::BTN_C,
        nec::BTN_NORTH,
        nec::BTN_WEST,
        nec::BTN_Z,
        nec::BTN_LT,
        nec::BTN_RT,
        nec::BTN_LT2,
        nec::BTN_RT2,
        nec::BTN_SELECT,
        nec::BTN_START,
        nec::BTN_MODE,
        nec::BTN_LTHUMB,
        nec::BTN_RTHUMB,
    ];

    const AXES: [EvCode; 12] = [
        nec::AXIS_LSTICKX,
        nec::AXIS_LSTICKY,
        nec::AXIS_LEFTZ,
        nec::AXIS_RSTICKX,
        nec::AXIS_RSTICKY,
        nec::AXIS_RIGHTZ,
        nec::AXIS_DPADX,
        nec::AXIS_DPADY,
        nec::AXIS_RT,
        nec::AXIS_LT,
        nec::AXIS_RT2,
        nec::AXIS_LT2,
    ];

    #[test]
    fn mapping() {
        Mapping::parse_sdl_mapping(TEST_STR, &BUTTONS, &AXES).unwrap();
    }

    /// A later token for an element replaces its `~` along with its target: the last says.
    #[test]
    fn a_remapped_axis_takes_its_last_tokens_inversion() {
        let line = "03000000260900008888000000010001,Remapped,lefty:a1~,lefty:a1,righty:a4,\
                    righty:a4~,";
        let m = Mapping::parse_sdl_mapping(line, &BUTTONS, &AXES).unwrap();
        assert!(!m.is_inverted(&AXES[1]), "a1's last token has no ~");
        assert!(m.is_inverted(&AXES[4]), "a4's last token has one");
    }

    #[test]
    fn from_data() {
        let uuid = Uuid::nil();
        let name = "Best Gamepad";
        let buttons = BUTTONS.iter().cloned().map(ev::Code).collect::<Vec<_>>();
        let axes = AXES.iter().cloned().map(ev::Code).collect::<Vec<_>>();

        let mut data = MappingData::new();
        data.insert_axis(axes[0], Axis::LeftStickX);
        data.insert_axis(axes[1], Axis::LeftStickY);
        data.insert_axis(axes[2], Axis::LeftZ);
        data.insert_axis(axes[3], Axis::RightStickX);
        data.insert_axis(axes[4], Axis::RightStickY);
        data.insert_axis(axes[5], Axis::RightZ);

        data.insert_btn(buttons[0], Button::South);
        data.insert_btn(buttons[1], Button::East);
        data.insert_btn(buttons[3], Button::North);
        data.insert_btn(buttons[4], Button::West);
        data.insert_btn(buttons[5], Button::Select);
        data.insert_btn(buttons[6], Button::Start);
        data.insert_btn(buttons[7], Button::DPadDown);
        data.insert_btn(buttons[8], Button::DPadLeft);
        data.insert_btn(buttons[9], Button::RightThumb);

        let (mappings, sdl_mappings) =
            Mapping::from_data(&data, &BUTTONS, &AXES, name, uuid).unwrap();
        let sdl_mappings = Mapping::parse_sdl_mapping(&sdl_mappings, &BUTTONS, &AXES).unwrap();
        assert_eq!(mappings, sdl_mappings);

        let incorrect_mappings = Mapping::from_data(&data, &BUTTONS, &AXES, "Inval,id name", uuid);
        assert_eq!(Err(MappingError::InvalidName), incorrect_mappings);

        data.insert_btn(ev::Code(nec::BTN_DPAD_RIGHT), Button::DPadRight);
        let incorrect_mappings = Mapping::from_data(&data, &BUTTONS, &AXES, name, uuid);
        assert_eq!(
            Err(MappingError::InvalidCode(ev::Code(nec::BTN_DPAD_RIGHT))),
            incorrect_mappings
        );

        data.insert_btn(ev::Code(BUTTONS[3]), Button::Unknown);
        let incorrect_mappings = Mapping::from_data(&data, &BUTTONS, &AXES, name, uuid);
        assert_eq!(Err(MappingError::UnknownElement), incorrect_mappings);
    }

    #[test]
    fn with_mappings() {
        let mappings = format!(
            "\nShould be ignored\nThis also should,be ignored\n\n{}",
            TEST_STR
        );
        let mut db = MappingDb::new();
        db.add_included_mappings();
        db.insert(&mappings);

        assert_eq!(
            Some(TEST_STR),
            db.get(Uuid::parse_str("03000000260900008888000000010001").unwrap())
        );
    }

    /// The SDL GUID of a USB device: bus, name CRC (gilrs never computes one), vendor, 0, product,
    /// 0, version, driver signature — little-endian, as SDL's `SDL_CreateJoystickGUID` writes it
    /// and as the Linux and macOS backends' `create_uuid` build it.
    fn usb_guid(vendor: u16, product: u16, version: u16) -> Uuid {
        let mut b = [0u8; 16];
        b[0..2].copy_from_slice(&0x03u16.to_le_bytes());
        b[4..6].copy_from_slice(&vendor.to_le_bytes());
        b[8..10].copy_from_slice(&product.to_le_bytes());
        b[12..14].copy_from_slice(&version.to_le_bytes());
        Uuid::from_bytes(b)
    }

    /// A database line for `guid` with no `platform:` field, so `MappingDb::insert` keeps it on
    /// every platform.
    fn line(guid: Uuid, name: &str) -> String {
        format!("{},{},a:b0,", guid.as_simple(), name)
    }

    #[test]
    fn a_version_the_database_lacks_falls_back_to_the_same_vendor_and_product() {
        let listed = line(usb_guid(0x045e, 0x028e, 0x0000), "listed");
        let mut db = MappingDb::new();
        db.insert(&listed);
        assert_eq!(
            db.get(usb_guid(0x045e, 0x028e, 0x0114)),
            Some(listed.as_str()),
            "SDL retries a GUID that names a vendor and a product with the version masked out, \
             so a firmware revision the database has no line for still finds its device's line",
        );
    }

    #[test]
    fn an_exact_version_wins_over_the_fallback() {
        let other = line(usb_guid(0x045e, 0x028e, 0x0000), "other version");
        let exact = line(usb_guid(0x045e, 0x028e, 0x0114), "exact version");
        let mut db = MappingDb::new();
        db.insert(&other);
        db.insert(&exact);
        assert_eq!(
            db.get(usb_guid(0x045e, 0x028e, 0x0114)),
            Some(exact.as_str())
        );
    }

    #[test]
    fn the_fallback_takes_the_first_line_inserted_as_sdl_does() {
        let first = line(usb_guid(0x045e, 0x028e, 0x0001), "first");
        let second = line(usb_guid(0x045e, 0x028e, 0x0000), "second");
        let mut db = MappingDb::new();
        db.insert(&first);
        db.insert(&second);
        let device = usb_guid(0x045e, 0x028e, 0x0114);
        assert_eq!(
            db.get(device),
            Some(first.as_str()),
            "SDL scans its list in insertion order and takes the first version-masked match",
        );
        // SDL replaces a re-added GUID's mapping where it stands, so it keeps its precedence.
        let revised = line(usb_guid(0x045e, 0x028e, 0x0001), "first, revised");
        db.insert(&revised);
        assert_eq!(db.get(device), Some(revised.as_str()));
    }

    #[test]
    fn no_fallback_without_both_a_vendor_and_a_product() {
        let mut db = MappingDb::new();
        db.insert(&line(usb_guid(0x0000, 0x028e, 0x0000), "no vendor"));
        assert_eq!(db.get(usb_guid(0x0000, 0x028e, 0x0114)), None);
    }

    #[test]
    fn no_fallback_without_a_product() {
        let mut db = MappingDb::new();
        db.insert(&line(usb_guid(0x045e, 0x0000, 0x0000), "no product"));
        assert_eq!(db.get(usb_guid(0x045e, 0x0000, 0x0114)), None);
    }

    #[test]
    fn no_fallback_for_a_guid_not_in_the_standard_form() {
        // A nonzero word between the vendor and the product: the GUID carries a name there, so
        // its "version" bytes are not a version.
        let named = |version| {
            let mut b = *usb_guid(0x045e, 0x028e, version).as_bytes();
            b[6] = b'x';
            Uuid::from_bytes(b)
        };
        let mut db = MappingDb::new();
        db.insert(&line(named(0x0000), "named"));
        assert_eq!(db.get(named(0x0114)), None);
    }

    #[test]
    fn no_fallback_for_an_mfi_guid_whose_version_field_is_a_capability_mask() {
        let mfi = |version| {
            let mut b = *usb_guid(0x045e, 0x028e, version).as_bytes();
            b[14] = b'm';
            Uuid::from_bytes(b)
        };
        let mut db = MappingDb::new();
        db.insert(&line(mfi(0x0000), "mfi"));
        assert_eq!(db.get(mfi(0x0114)), None);
    }

    #[test]
    fn the_default_table_maps_nothing_a_pad_lacks() {
        let mapping = Mapping::default_for(&[], &[]);
        assert!(
            mapping.mappings.is_empty(),
            "a pad with no elements must map no code, but the default table kept {:?}",
            mapping.mappings,
        );
    }

    /// Each target `mapping` gives more than one code, with those codes — empty when the mapping is
    /// one-to-one.
    fn shared_targets(mapping: &Mapping) -> Vec<(AxisOrBtn, Vec<EvCode>)> {
        let mut by_target: HashMap<AxisOrBtn, Vec<EvCode>> = HashMap::new();
        for (&code, &target) in &mapping.mappings {
            by_target.entry(target).or_default().push(code);
        }
        by_target
            .into_iter()
            .filter(|(_, codes)| codes.len() > 1)
            .collect()
    }

    #[test]
    fn the_default_table_never_gives_two_present_codes_one_control() {
        // A pad with every element the table names, so nothing is pruned.
        let every: Vec<EvCode> = DEFAULT_TABLE.iter().map(|&(code, _)| code).collect();
        let mapping = Mapping::default_for(&every, &every);
        assert_eq!(
            shared_targets(&mapping),
            vec![],
            "(control, its elements) for each control the default table gives two elements",
        );
    }

    #[test]
    fn a_trigger_button_beats_an_axis_the_backend_calls_the_same_trigger() {
        let mapping = Mapping::default_for(&[nec::BTN_LT2], &[nec::AXIS_LT2]);
        assert_eq!(
            (mapping.map(&nec::BTN_LT2), mapping.map(&nec::AXIS_LT2)),
            (Some(AxisOrBtn::Btn(Button::LeftTrigger2)), None),
        );
    }

    /// The bundled database against the element list the IOKit backend builds, so these tests
    /// read a pad exactly as `GamepadData::new` does without the pad.
    #[cfg(all(target_os = "macos", not(feature = "gc-backend")))]
    mod iokit {
        use super::*;

        // HID Usage Tables: the Button page, and the Generic Desktop page's axis usages.
        const PAGE_GENERIC_DESKTOP: u32 = 0x01;
        const PAGE_BUTTON: u32 = 0x09;
        const X: u32 = 0x30;
        const Y: u32 = 0x31;
        const Z: u32 = 0x32;
        const RX: u32 = 0x33;
        const RY: u32 = 0x34;
        const RZ: u32 = 0x35;

        /// The axes of an Xbox 360 controller's HID descriptor.
        const XBOX_360_AXES: [u32; 6] = [X, Y, Z, RX, RY, RZ];
        /// The axes of a DirectInput pad's HID descriptor: the right stick is Z and Rz.
        const DIRECTINPUT_AXES: [u32; 4] = [X, Y, Z, RZ];

        fn bundled() -> MappingDb {
            let mut db = MappingDb::new();
            db.add_included_mappings();
            db
        }

        /// The elements of a pad `line` describes, given its descriptor's axis usages: one button
        /// per `bN` the line names, in usage order — the order `collect_axes_and_buttons` sorts
        /// them into, which is what makes `bN` the Nth button.
        fn elements_of(line: &str, axis_usages: &[u32]) -> (Vec<EvCode>, Vec<EvCode>) {
            let (mut buttons, mut axes) = (0, 0);
            let mut parser = Parser::new(line);
            while let Some(token) = parser.next_token() {
                match token {
                    Ok(Token::ButtonMapping { from, .. }) => buttons = buttons.max(from + 1),
                    Ok(Token::AxisMapping { from, .. }) => axes = axes.max(from + 1),
                    _ => {}
                }
            }
            assert_eq!(
                usize::from(axes),
                axis_usages.len(),
                "{line} names a different number of axes than the descriptor given for it",
            );
            let buttons = (1..=u32::from(buttons))
                .map(|usage| EvCode::from_hid_usage(PAGE_BUTTON, usage))
                .collect();
            let axes = axis_usages
                .iter()
                .map(|&usage| EvCode::from_hid_usage(PAGE_GENERIC_DESKTOP, usage))
                .collect();
            (buttons, axes)
        }

        /// The Mac line for the Xbox 360 controller (`045E:028E`) at version 0 — the one that
        /// names its guide button. (The database also lists the Steam Virtual Gamepad under the
        /// same vendor and product at version 1, without one.)
        fn xbox_360_line(db: &MappingDb) -> &str {
            db.get(usb_guid(0x045e, 0x028e, 0x0000))
                .expect("the bundled database lists the 360")
        }

        #[test]
        fn a_360_at_an_unlisted_version_reads_its_l3_as_left_thumb() {
            let db = bundled();
            // The arcade stick of PGM-017: a 360 clone reporting version 0x0114.
            let line = db.get(usb_guid(0x045e, 0x028e, 0x0114)).expect(
                "no database line for 045E:028E at version 0x0114, so the pad falls to the \
                 default table",
            );
            let (buttons, axes) = elements_of(line, &XBOX_360_AXES);
            let mapping = Mapping::parse_sdl_mapping(line, &buttons, &axes).unwrap();
            assert_eq!(
                mapping.map(&buttons[6]),
                Some(AxisOrBtn::Btn(Button::LeftThumb)),
                "HID button 7 is the 360's left stick click (`leftstick:b6`) in {line}",
            );
        }

        /// What a consumer does to give such a pad its guide button back (pgm does it for its
        /// author's stick): add the 360's version-0 line re-keyed to the pad's version, through
        /// `GilrsBuilder::add_mappings`, which inserts before the bundled lines. The re-keyed line
        /// is an exact match, so neither the bundled lines nor the version fallback displace it.
        #[test]
        fn a_line_added_for_an_unlisted_version_reads_its_guide_button_as_mode() {
            let at_0114 = usb_guid(0x045e, 0x028e, 0x0114);
            let listed = xbox_360_line(&bundled()).to_owned();
            let (_, layout) = listed.split_once(',').unwrap();
            let added = format!("{},{layout}", at_0114.as_simple());

            let mut db = MappingDb::new();
            db.insert(&added);
            db.add_included_mappings();

            let line = db.get(at_0114).unwrap();
            let (buttons, axes) = elements_of(line, &XBOX_360_AXES);
            let mapping = Mapping::parse_sdl_mapping(line, &buttons, &axes).unwrap();
            assert_eq!(
                mapping.map(&buttons[10]),
                Some(AxisOrBtn::Btn(Button::Mode)),
                "HID button 11 is the 360's guide button (`guide:b10`), but {line} does not read \
                 it as Mode",
            );
        }

        /// **A Backbone's stick pushed up reads up** (retro-trainer PLAN-bot BX-28): its Mac line
        /// says `lefty:a1~,righty:a3~`, its raw Y being high at the top, so through the dispatch
        /// (`gamepad::mapped_axis`) a raw up reads as a positive `LeftStickY` and `RightStickY`,
        /// gilrs's up, and a raw down as negative.
        #[test]
        fn a_backbone_stick_pushed_up_reads_up() {
            use crate::gamepad::{mapped_axis, MappedAxis};
            let line = bundled()
                .get(usb_guid(0x358a, 0x0201, 0x0100))
                .expect("the bundled database lists the Backbone One")
                .to_owned();
            assert!(
                line.contains("lefty:a1~") && line.contains("righty:a3~"),
                "{line}"
            );
            let (buttons, axes) = elements_of(&line, &DIRECTINPUT_AXES);
            let mapping = Mapping::parse_sdl_mapping(&line, &buttons, &axes).unwrap();
            let info = gilrs_core::AxisInfo {
                min: 0,
                max: 255,
                deadzone: None,
            };
            for (code, stick) in [(axes[1], Axis::LeftStickY), (axes[3], Axis::RightStickY)] {
                for (raw, up) in [(255, true), (0, false)] {
                    let got = mapped_axis(&mapping, &info, raw, ev::Code(code));
                    let MappedAxis::Axis(a, v) = got else {
                        panic!("{stick:?}: {got:?}")
                    };
                    assert_eq!(a, stick, "the element a{{1,3}} is");
                    assert_eq!(
                        v > 0.0,
                        up,
                        "{stick:?} at raw {raw} reads {v}: up is positive"
                    );
                }
            }
        }

        /// The hat's codes, as the IOKit backend appends them after the descriptor's axes.
        const HATS: [EvCode; 2] = [nec::AXIS_DPADX, nec::AXIS_DPADY];

        /// Each d-pad direction with the code `axis_dpad_to_button` writes it under.
        fn hat_directions() -> [(Button, EvCode); 4] {
            [
                Button::DPadUp,
                Button::DPadDown,
                Button::DPadLeft,
                Button::DPadRight,
            ]
            .map(|direction| (direction, direction.hat_code().unwrap().0))
        }

        /// A GP2040-CE in PS4 mode reports as a Razer Panthera PS4 (`1532:0401`). Its line puts
        /// `rightstick:b11`, `guide:b12` and `touchpad:b13` on HID buttons 12-14, which were the
        /// codes its hat's directions were written under: `GamepadState` keeps one slot per code,
        /// so Up read as R3 and tapping it released a held R3.
        #[test]
        fn a_hat_direction_never_shares_a_code_with_a_button() {
            let db = bundled();
            let line = db
                .get(usb_guid(0x1532, 0x0401, 0x0001))
                .expect("the bundled database lists the Razer Panthera PS4");
            let (buttons, mut axes) = elements_of(line, &[X, Y, Z, RX, RY, RZ]);
            axes.extend(HATS);
            let mapping = Mapping::parse_sdl_mapping(line, &buttons, &axes).unwrap();

            for (direction, code) in hat_directions() {
                assert!(
                    !buttons.contains(&code),
                    "the hat's {direction:?} is written under {code}, which is one of the pad's \
                     buttons, so the two share one slot of state",
                );
                assert_eq!(
                    mapping.map(&code),
                    Some(AxisOrBtn::Btn(direction)),
                    "the code the hat's {direction:?} is written under reads as another control \
                     in {line}",
                );
                assert_eq!(
                    mapping.state_code(direction),
                    Some(code),
                    "`is_pressed({direction:?})` reads a code the hat never writes",
                );
            }
            for (index, control) in [(11, Button::RightThumb), (12, Button::Mode)] {
                assert_eq!(
                    mapping.map(&buttons[index]),
                    Some(AxisOrBtn::Btn(control)),
                    "HID button {} is {control:?} in {line}",
                    index + 1,
                );
            }
        }

        /// A pad with no line and fewer than 12 buttons has no d-pad buttons in the default table,
        /// so `axis_dpad_to_button` turns its hat into them; `is_pressed` must read them where
        /// that filter writes them.
        #[test]
        fn an_unlisted_hat_pads_d_pad_reads_where_the_filter_writes_it() {
            let buttons: Vec<EvCode> = (1..=10)
                .map(|usage| EvCode::from_hid_usage(PAGE_BUTTON, usage))
                .collect();
            let axes: Vec<EvCode> = DIRECTINPUT_AXES
                .iter()
                .map(|&usage| EvCode::from_hid_usage(PAGE_GENERIC_DESKTOP, usage))
                .chain(HATS)
                .collect();
            let mapping = Mapping::default_for(&buttons, &axes);
            for (direction, code) in hat_directions() {
                assert_eq!(
                    mapping.state_code(direction),
                    Some(code),
                    "`is_pressed({direction:?})` reads a code the hat never writes",
                );
            }
        }

        /// The DirectInput layout most unlisted Mac pads have — 69 of the bundled Mac lines put
        /// `lefttrigger:b6,righttrigger:b7` — reads its triggers off buttons 7 and 8, not off the
        /// right stick's Z and Rz.
        #[test]
        fn the_default_table_reads_a_directinput_pads_triggers_as_its_database_line_does() {
            let db = bundled();
            // Logitech F310 in DirectInput mode.
            let line = db
                .get(usb_guid(0x046d, 0xc216, 0x0000))
                .expect("the bundled database lists the F310");
            let (buttons, axes) = elements_of(line, &DIRECTINPUT_AXES);
            let listed = Mapping::parse_sdl_mapping(line, &buttons, &axes).unwrap();
            let default = Mapping::default_for(&buttons, &axes);
            let triggers = [
                AxisOrBtn::Btn(Button::LeftTrigger2),
                AxisOrBtn::Btn(Button::RightTrigger2),
            ];
            let read = |mapping: &Mapping| {
                buttons
                    .iter()
                    .chain(&axes)
                    .filter(|code| mapping.map(code).is_some_and(|t| triggers.contains(&t)))
                    .map(|code| (*code, mapping.map(code)))
                    .collect::<Vec<_>>()
            };
            assert_eq!(read(&listed).len(), 2, "{line} names both triggers");
            assert_eq!(
                read(&default),
                read(&listed),
                "(element, control) for each trigger the default table reads, against {line}",
            );
        }
    }
}
