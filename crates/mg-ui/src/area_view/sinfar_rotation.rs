//! Rotation rings for static placeables with the Sinfar XDATA editor enabled.
use super::{AreaView, Drag, Moonglow, ObjectKind};
use glam::{Mat4, Quat, Vec3};
use mg_edit::{Command, GffPath};
use mg_preview::sinfar::{Adjustment, XData};

// Physical model axes X, Y, Z correspond to Sinfar fields Z, Y, X.
// See XData::preview_matrix: Rz(-X) * Ry(-Y) * Rx(Z).
const FIELDS: [Adjustment; 3] =
    [Adjustment::OrientationZ, Adjustment::OrientationY, Adjustment::OrientationX];
pub(super) const LABELS: [&str; 3] = ["XDATA Z Rotation", "XDATA Y Rotation", "XDATA X Rotation"];

#[derive(Debug, Clone, Copy)]
pub(super) struct Pose {
    degrees: [f32; 3],
    pub offset: Vec3,
}

impl Pose {
    fn read(data: &XData) -> Option<Self> {
        let degrees = FIELDS.map(|field| data.adjustment(field) as f32);
        let offset = data.preview_matrix().unwrap_or(Mat4::IDENTITY).w_axis.truncate();
        (degrees.iter().all(|v| v.is_finite()) && offset.is_finite())
            .then_some(Self { degrees, offset })
    }

    /// Positive rotation of this *field* in the object's unposed local frame.
    pub(super) fn normal(self, axis: usize) -> Vec3 {
        let z = Quat::from_rotation_z(-self.degrees[2].to_radians());
        match axis {
            0 => z * Quat::from_rotation_y(-self.degrees[1].to_radians()) * Vec3::X,
            1 => z * -Vec3::Y,
            _ => -Vec3::Z,
        }
    }
    /// The composed model already has its original XDATA transform. Rotate it
    /// around its translated pivot by just the change in this field.
    fn delta(self, axis: usize, by: f32) -> Mat4 {
        let rotation = Quat::from_axis_angle(self.normal(axis), by);
        Mat4::from_rotation_translation(rotation, self.offset - rotation * self.offset)
    }
}

pub(super) fn read_selection(app: &mut Moonglow, ctx: &egui::Context, view: &mut AreaView) {
    view.sinfar_rotations.clear();
    if !view.turn_ring
        || view.read_only.is_some()
        || !view.show[ObjectKind::Placeable.index()]
        || !(ctx.input(|i| i.modifiers.shift) || matches!(view.drag, Some(Drag::Tilt { .. })))
    {
        return;
    }
    let Some(model) = &view.model else { return };
    let git = view.git();
    let mut selected = view
        .selected_indices()
        .map(|i| &model.objects[i])
        .filter(|o| o.kind == ObjectKind::Placeable && o.is_static && !o.locked)
        .peekable();
    if selected.peek().is_none() {
        return;
    }
    let Some(doc) = app.ws.as_mut().and_then(|ws| ws.doc(&git).ok()) else { return };
    let Some(objects) = doc.root.list(ObjectKind::Placeable.list()) else { return };
    let poses = selected
        .filter_map(|o| {
            let object = objects.get(o.index)?;
            let path = GffPath::root().item(o.kind.list(), o.index);
            let enabled =
                app.window_ids
                    .get(&(view.area, path))
                    .and_then(|id| {
                        ctx.data(|d| d.get_temp::<bool>(crate::blueprint::sinfar_mode_id(*id)))
                    })
                    .unwrap_or_else(|| {
                        object.list("VarTable").unwrap_or_default().iter().any(|v| {
                            v.string("Name") == Some(b"XDATA") && v.integer("Type") == Some(3)
                        })
                    });
            if !enabled {
                return None;
            }
            Some((o.index, Pose::read(&XData::from_object(object).ok()?)?))
        })
        .collect();
    view.sinfar_rotations = poses;
}

pub(super) struct Turn {
    pub object: usize,
    pub index: usize,
    pub value: f32,
    pub by: f32,
    pub delta: Mat4,
}

pub(super) fn turns(view: &AreaView) -> Vec<Turn> {
    let Some(Drag::Tilt { ring, angle, .. }) = view.drag else { return Vec::new() };
    if !ring.sinfar || angle == 0.0 {
        return Vec::new();
    }
    let Some(anchor) = view.sinfar_rotations.get(&ring.of.1) else { return Vec::new() };
    let was = anchor.degrees[ring.axis].to_radians();
    let by = (mg_area::arrange::snap_rotation(was + angle, view.snap.1) - was).to_degrees();
    view.sinfar_rotations
        .iter()
        .filter_map(|(&index, pose)| {
            let old = pose.degrees[ring.axis];
            let value = (((old + by + 180.0).rem_euclid(360.0) - 180.0) * 100.0).round() / 100.0;
            let by = super::handles::wrapped((value - old).to_radians());
            if by.abs() < 1e-6 {
                return None;
            }
            let delta = pose.delta(ring.axis, by);
            Some(Turn {
                object: view.object_at(ObjectKind::Placeable, index)?,
                index,
                value,
                by,
                delta,
            })
        })
        .collect()
}

pub(super) fn commit(app: &mut Moonglow, view: &AreaView, axis: usize) {
    let key = view.git();
    let Some(doc) = app.ws.as_mut().and_then(|ws| ws.doc(&key).ok()) else { return };
    let mut edits = Vec::new();
    for turn in turns(view) {
        let path = GffPath::root().item(ObjectKind::Placeable.list(), turn.index);
        let Some(object) = path.get(&doc.root) else { return };
        match crate::blueprint::xdata_edit(key, path, object, |x| {
            x.set_adjustment(FIELDS[axis], f64::from(turn.value))
        }) {
            Ok(edit) => edits.extend(edit),
            Err(reason) => {
                app.log.warn(format!("Could not rotate Sinfar placeable: {reason}"));
                return;
            }
        }
    }
    if !edits.is_empty() {
        app.actions.push(crate::Action::Apply(Command::new("Rotate Sinfar XDATA", edits)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mg_preview::sinfar::Adjustment::*;

    #[test]
    fn sinfar_ring_delta_matches_saved_matrix_on_every_axis() {
        let mut data = XData::default();
        for (f, v) in [
            (Scale, 2.5),
            (PositionX, 2.0),
            (PositionY, -0.5),
            (PositionZ, 1.0),
            (OrientationX, 22.0),
            (OrientationY, 51.0),
            (OrientationZ, -30.0),
        ] {
            data.set_adjustment(f, v).unwrap();
        }
        let original = data.encode().unwrap().unwrap();
        let base = data.preview_matrix().unwrap();
        let pose = Pose::read(&data).unwrap();
        for (axis, field) in FIELDS.into_iter().enumerate() {
            let mut edited = XData::decode(original.as_bytes()).unwrap();
            let by = 37.0_f32.to_radians();
            let delta = pose.delta(axis, by);
            edited.set_adjustment(field, data.adjustment(field) + 37.0).unwrap();
            assert!((delta * base).abs_diff_eq(edited.preview_matrix().unwrap(), 1e-5));
        }
    }
}
