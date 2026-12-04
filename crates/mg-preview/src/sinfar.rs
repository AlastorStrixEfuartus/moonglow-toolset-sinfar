//! Sinfar's placeable XDATA string local, in NeverBlender's PcPartXData format.
//! The compact palette and other color blocks survive edits to the placeable fields.
use mg_gff::Struct;
use std::collections::BTreeMap;

const PALETTES: u16 = 1 | 2 | 0x40;
const FLOAT_FLAGS: [u16; 7] = [4, 8, 0x10, 0x20, 0x100, 0x200, 0x400];
const RGBA: u16 = 0x800;
const MAP: u16 = 0x1000;
const ALPHABET: &[u8; 64] = b"abcdefghijklmnopqrstuvwxyz0123456789_-||,.:;!@#$%^&*()[]{}+=><~?";
pub type Mappings = BTreeMap<String, String>;

/// Editable placeable adjustments. Orientation is displayed in degrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adjustment {
    Scale,
    PositionX,
    PositionY,
    PositionZ,
    OrientationX,
    OrientationY,
    OrientationZ,
    Red,
    Green,
    Blue,
    Alpha,
}

impl Adjustment {
    pub fn range(self) -> std::ops::RangeInclusive<f64> {
        match self {
            Self::Scale => 0.01..=100.0,
            Self::PositionX | Self::PositionY | Self::PositionZ => {
                f64::from(f32::MIN)..=f64::from(f32::MAX)
            }
            Self::OrientationX | Self::OrientationY | Self::OrientationZ => -360.0..=360.0,
            Self::Red | Self::Green | Self::Blue | Self::Alpha => -128.0..=127.0,
        }
    }

    fn neutral(self) -> f64 {
        if self == Self::Scale { 1.0 } else { 0.0 }
    }

    fn angle(self) -> bool {
        matches!(self, Self::OrientationX | Self::OrientationY | Self::OrientationZ)
    }
}

#[derive(Debug, Default)]
pub struct XData {
    palette_flags: u16,
    palettes: Vec<u8>,
    floats: [Option<[u8; 4]>; 7],
    rgba: Option<[Option<u8>; 16]>,
    pub textures: Mappings,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let (part, rest) = self.0.split_at_checked(n).ok_or("Truncated XDATA")?;
        self.0 = rest;
        Ok(part)
    }
    fn byte(&mut self) -> Result<u8, &'static str> {
        Ok(self.take(1)?[0])
    }
    fn mask(&mut self, shift: u32) -> Result<u16, &'static str> {
        let first = self.byte()?;
        Ok(u16::from(first & 127)
            | if first & 128 != 0 { u16::from(self.byte()?) << shift } else { 0 })
    }
}

impl XData {
    pub fn from_object(object: &Struct) -> Result<Self, &'static str> {
        let mut found = object
            .list("VarTable")
            .unwrap_or_default()
            .iter()
            .filter(|v| v.string("Name") == Some(b"XDATA") && v.integer("Type") == Some(3));
        let Some(var) = found.next() else { return Ok(Self::default()) };
        if found.next().is_some() {
            return Err("Multiple XDATA string locals");
        }
        Self::decode(var.string("Value").ok_or("Invalid XDATA string local")?)
    }

    pub fn decode(hex: &[u8]) -> Result<Self, &'static str> {
        if hex.is_empty() {
            return Ok(Self::default());
        }
        let (pairs, remainder) = hex.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err("Incomplete hexadecimal XDATA byte");
        }
        let bytes: Vec<u8> = pairs
            .iter()
            .map(|p| {
                let pair = std::str::from_utf8(p).map_err(|_| "Invalid hexadecimal XDATA")?;
                if !p.iter().all(u8::is_ascii_hexdigit) {
                    return Err("Invalid hexadecimal XDATA");
                }
                u8::from_str_radix(pair, 16).map_err(|_| "Invalid hexadecimal XDATA")
            })
            .collect::<Result<_, _>>()?;
        let mut r = Reader(&bytes);
        let flags = r.mask(8)?;
        if flags & !0x1f7f != 0 {
            return Err("Unsupported XDATA flags");
        }
        let payload = r.0;
        for flag in [1, 2, 0x40] {
            if flags & flag != 0 {
                let channels = (r.mask(7)? & 0x3ff).count_ones() as usize;
                r.take(if flag == 1 { channels.div_ceil(2) } else { channels })?;
            }
        }
        let palettes = payload[..payload.len() - r.0.len()].to_vec();
        let mut floats = [None; 7];
        for (flag, value) in FLOAT_FLAGS.into_iter().zip(&mut floats) {
            if flags & flag != 0 {
                *value = Some(r.take(4)?.try_into().unwrap());
            }
        }
        let rgba = if flags & RGBA == 0 {
            None
        } else {
            let mask = r.mask(8)?;
            let mut channels = [None; 16];
            for (i, channel) in channels.iter_mut().enumerate() {
                if mask & (1 << i) != 0 {
                    *channel = Some(r.byte()?);
                }
            }
            Some(channels)
        };
        let mut textures = Mappings::new();
        if flags & MAP != 0 {
            loop {
                let lens = r.byte()?;
                if lens == 0 {
                    break;
                }
                let old = usize::from(lens & 15) + 1;
                let len = old + usize::from(lens >> 4) + 1;
                let mut name = String::with_capacity(len);
                while name.len() < len {
                    let count = (len - name.len()).min(4);
                    let mut fourth = 0;
                    for (i, &byte) in r.take(count.min(3))?.iter().enumerate() {
                        name.push(ALPHABET[(byte & 63) as usize] as char);
                        fourth |= (byte >> 6) << (2 * i);
                    }
                    if count == 4 {
                        name.push(ALPHABET[fourth as usize] as char)
                    }
                }
                let new = name.split_off(old);
                textures.insert(name, new);
            }
        }
        if !r.0.is_empty() {
            return Err("Unrecognized trailing XDATA bytes");
        }
        Ok(Self { palette_flags: flags & PALETTES, palettes, floats, rgba, textures })
    }

    /// The value in the units used by the portal's controls.
    pub fn adjustment(&self, field: Adjustment) -> f64 {
        let i = field as usize;
        if let Some(value) = self.floats.get(i) {
            let value = value.map_or(field.neutral(), |bytes| f64::from(f32::from_le_bytes(bytes)));
            return if field.angle() { value.to_degrees() } else { value };
        }
        self.rgba
            .and_then(|rgba| rgba[i - FLOAT_FLAGS.len()])
            .map_or(0.0, |byte| f64::from(byte as i8))
    }

    /// The model-space transform used for the preview. The Sinfar VFX
    /// importer in NeverBlender uses these axes for the same PcPartXData rotation.
    pub(crate) fn preview_matrix(&self) -> Option<glam::Mat4> {
        use glam::{Mat4, Vec3};
        let [scale, x, y, z, rx, ry, rz] = std::array::from_fn(|i| {
            self.floats[i]
                .map(f32::from_le_bytes)
                .filter(|value| value.is_finite())
                .unwrap_or(if i == 0 { 1.0 } else { 0.0 })
        });
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let offset = Vec3::new(x, y, z) * scale;
        if !offset.is_finite() {
            return None;
        }
        let matrix = Mat4::from_translation(offset)
            * Mat4::from_rotation_z(-rx)
            * Mat4::from_rotation_y(-ry)
            * Mat4::from_rotation_x(rz)
            * Mat4::from_scale(Vec3::splat(scale));
        (matrix != Mat4::IDENTITY).then_some(matrix)
    }

    /// The four signed XDATA components. Rendering applies two texture levels per step.
    pub(crate) fn preview_rgba(&self) -> [i8; 4] {
        let rgba = self.rgba.unwrap_or_default();
        std::array::from_fn(|i| rgba[i].unwrap_or(0) as i8)
    }

    /// Change just one component. Neutral values have no entry in the wire format.
    pub fn set_adjustment(&mut self, field: Adjustment, value: f64) -> Result<bool, &'static str> {
        if !value.is_finite() {
            return Err("Sinfar XDATA adjustments must be finite");
        }
        let i = field as usize;
        let value = if field.angle() { (value % 360.0).to_radians() } else { value };
        if let Some(current) = self.floats.get_mut(i) {
            let value = value as f32;
            if !value.is_finite()
                || (field == Adjustment::Scale && !(0.01..=100.0).contains(&value))
            {
                return Err("Invalid Sinfar XDATA scaling or position");
            }
            let next = (f64::from(value) != field.neutral()).then(|| value.to_le_bytes());
            return Ok(std::mem::replace(current, next) != next);
        }
        if !field.range().contains(&value) || value.fract() != 0.0 {
            return Err("Sinfar RGBA adjustments must be integers from -128 to 127");
        }
        let i = i - FLOAT_FLAGS.len();
        let next = (value != 0.0).then_some(value as i8 as u8);
        if self.rgba.and_then(|rgba| rgba[i]) == next {
            return Ok(false);
        }
        let rgba = self.rgba.get_or_insert([None; 16]);
        rgba[i] = next;
        if rgba.iter().all(Option::is_none) {
            self.rgba = None;
        }
        Ok(true)
    }

    /// No string is needed once the last texture and all other appearance data are gone.
    pub fn encode(&self) -> Result<Option<String>, &'static str> {
        let mut flags = self.palette_flags;
        for (flag, value) in FLOAT_FLAGS.into_iter().zip(&self.floats) {
            if value.is_some() {
                flags |= flag;
            }
        }
        if self.rgba.is_some() {
            flags |= RGBA;
        }
        if !self.textures.is_empty() {
            flags |= MAP;
        }
        if flags == 0 {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        push_mask(&mut bytes, flags);
        bytes.extend_from_slice(&self.palettes);
        for value in self.floats.iter().flatten() {
            bytes.extend_from_slice(value);
        }
        if let Some(rgba) = &self.rgba {
            let mask = rgba
                .iter()
                .enumerate()
                .fold(0, |mask, (i, channel)| mask | (u16::from(channel.is_some()) << i));
            push_mask(&mut bytes, mask);
            bytes.extend(rgba.iter().flatten());
        }
        for (old, new) in &self.textures {
            if !(1..=16).contains(&old.len()) || !(1..=16).contains(&new.len()) {
                return Err("Sinfar texture names must be 1 to 16 characters");
            }
            let lengths = (old.len() - 1) | ((new.len() - 1) << 4);
            if lengths == 0 {
                return Err("Sinfar cannot encode a one-letter to one-letter mapping");
            }
            bytes.push(lengths as u8);
            let name = old
                .bytes()
                .chain(new.bytes())
                .map(|b| {
                    ALPHABET
                        .iter()
                        .position(|c| *c == b.to_ascii_lowercase())
                        .map(|n| n as u8)
                        .ok_or("Character outside Sinfar's texture alphabet")
                })
                .collect::<Result<Vec<_>, _>>()?;
            for group in name.chunks(4) {
                let fourth = group.get(3).copied().unwrap_or(0);
                for (i, &val) in group.iter().take(3).enumerate() {
                    bytes.push(val | (((fourth >> (2 * i)) & 3) << 6));
                }
            }
        }
        if !self.textures.is_empty() {
            bytes.push(0)
        }
        Ok(Some(bytes.iter().map(|b| format!("{b:02X}")).collect()))
    }
}

fn push_mask(bytes: &mut Vec<u8>, mask: u16) {
    bytes.push(mask as u8 | if mask >= 256 { 128 } else { 0 });
    if mask >= 256 {
        bytes.push((mask >> 8) as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn placeable_from_sinfar_housing_erf() {
        let s = "8010AD92E40D4213548D004B930043A40E410803080D00";
        let d = XData::decode(s.as_bytes()).unwrap();
        assert_eq!(d.textures["s_nocturnalsta"], "ds_obsidian");
        assert_eq!(d.encode().unwrap().as_deref(), Some(s));
    }
    #[test]
    fn sinfar_generator_fixture_round_trips_all_adjustments_and_texture_mapping() {
        use Adjustment::*;
        // Generated by the public Sinfar XDATA generator from the values below.
        let fixture = "BC1F0000C03F00001040000060C00000803EDB0F493FDB0FC93FE4CB96400F807FFF4055521324005192C1081100";
        let entries = [
            (Scale, 1.5),
            (PositionX, 2.25),
            (PositionY, -3.5),
            (PositionZ, 0.25),
            (OrientationX, 45.0),
            (OrientationY, 90.0),
            (OrientationZ, 270.0),
            (Red, -128.0),
            (Green, 127.0),
            (Blue, -1.0),
            (Alpha, 64.0),
        ];
        let read = XData::decode(fixture.as_bytes()).unwrap();
        assert_eq!(read.encode().unwrap().as_deref(), Some(fixture));
        let mut written = XData::default();
        for (field, value) in entries {
            assert!((read.adjustment(field) - value).abs() < 0.00001);
            assert!(written.set_adjustment(field, value).unwrap());
        }
        written.textures.insert("st_bar".into(), "s_bird".into());
        assert_eq!(written.encode().unwrap().as_deref(), Some(fixture));
        for (field, _) in entries {
            assert!(written.set_adjustment(field, field.neutral()).unwrap());
        }
        assert_eq!(written.encode().unwrap().as_deref(), Some("801055521324005192C1081100"));
        written.textures.clear();
        assert_eq!(written.encode().unwrap(), None);
    }

    #[test]
    fn sinfar_adjustment_edit_keeps_other_color_channels_and_palette_bytes() {
        let mut data = XData::decode(b"810807341281010B2C").unwrap();
        assert_eq!(data.adjustment(Adjustment::Red), 11.0);
        data.set_adjustment(Adjustment::Red, -2.0).unwrap();
        data.set_adjustment(Adjustment::PositionZ, 0.25).unwrap();
        assert_eq!(data.encode().unwrap().as_deref(), Some("A1080734120000803E8101FE2C"));
    }

    #[test]
    fn sinfar_square_keeps_rgb_steps_and_its_replacement_texture() {
        let wire = "801807CECECEBCCFA413D22417249B419B0F0B244418918E021D00";
        let data = XData::decode(wire.as_bytes()).unwrap();
        assert_eq!(data.preview_rgba(), [-50, -50, -50, 0]);
        assert_eq!(data.textures.get("p_tls_xd_1by1").map(String::as_str), Some("plc_eyerock3"));
        assert_eq!(data.encode().unwrap().as_deref(), Some(wire));
    }

    #[test]
    fn reset_keeps_the_other_fields_byte_for_byte() {
        let mut d = XData::decode(b"84100000803F55521324005192C1081100").unwrap();
        assert_eq!(d.textures.remove("st_bar").as_deref(), Some("s_bird"));
        assert_eq!(d.encode().unwrap().as_deref(), Some("040000803F"));
        for bad in ["88", "80FF", "801055521324", "ZZ", "00F0"] {
            assert!(XData::decode(bad.as_bytes()).is_err());
        }
    }
}
