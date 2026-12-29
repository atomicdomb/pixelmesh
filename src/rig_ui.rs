//! Rigging and animation in the app: editing bones, skin weights, posing, the timeline.

use crate::app::{App, SelMode};
use crate::viewport::{line_param, plane_hit};
use eframe::egui::{self, Color32, Key, PointerButton, Pos2, RichText, Sense, Stroke};
use glam::{Quat, Vec3};
use pixelmesh::icons::Icon;
use pixelmesh::rig::{Clip, Ease, Influences, Pose, Rig};

const MUTED: Color32 = Color32::from_rgb(138, 144, 156);
const ACCENT: Color32 = Color32::from_rgb(255, 150, 40);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RigMode {
    /// Ordinary modelling.
    Off,
    /// Edit the skeleton in its rest position.
    Bones,
    /// Paint which vertices follow which bone.
    Weights,
    /// Pose the skeleton and set keys.
    Pose,
}

/// Which bit of a bone was picked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    Head,
    Tail,
    Body,
}

enum DragKind {
    /// Rest-position joints being moved: (bone, is the tail, where it started).
    Joints(Vec<(usize, bool, Vec3)>),
    Rotate,
    Move,
    Scale,
}

struct RigDrag {
    kind: DragKind,
    start_mouse: Pos2,
    /// World point the drag turns or scales about, or the joint being moved.
    pivot: Vec3,
    /// Pose of the bone when the drag began, and the combined turn of its parents.
    start_pose: Pose,
    parent_rot: Quat,
    /// Started from the keyboard: follows the mouse until a click. Otherwise it ends on release.
    modal: bool,
    /// Axis the drag is held to: which of X / Y / Z, and whether it is the bone's own axis.
    axis: Option<(usize, bool)>,
    /// The bone's own axes in the world when the drag began.
    bone_axes: [Vec3; 3],
    /// The bone was made by this drag: a drag too short to be a bone removes it again.
    new_bone: bool,
    readout: String,
}

impl RigDrag {
    fn axis_vec(&self) -> Option<Vec3> {
        self.axis.map(|(i, own)| if own { self.bone_axes[i] } else { [Vec3::X, Vec3::Y, Vec3::Z][i] })
    }

    fn axis_label(&self) -> String {
        match self.axis {
            None => String::new(),
            Some((i, false)) => format!(" along {}", ["X", "Y", "Z"][i]),
            Some((i, true)) => format!(" along the bone's own {}", ["X (across it)", "Y (its length)", "Z (across it)"][i]),
        }
    }
}

/// What a rigged object looked like last frame, to notice edits and whole-object moves.
struct Seen {
    positions: Vec<Vec3>,
    bones: u64,
}

pub struct RigUi {
    pub mode: RigMode,
    /// Selected bone of the active object.
    pub bone: Option<usize>,
    part: Part,
    drag: Option<RigDrag>,
    /// Current clip of the active object and the frame shown.
    pub clip: usize,
    pub frame: i32,
    pub playing: bool,
    /// Playback position in frames, fractional.
    play_pos: f64,
    last_time: f64,
    /// Changing a pose writes a key at the current frame.
    pub auto_key: bool,
    /// Copied pose, by bone name.
    clipboard: Vec<(String, Pose)>,
    /// Weight used by "Assign".
    pub weight: f32,
    /// Rigged objects as last seen, to carry weights across mesh edits and bones across object moves.
    seen: std::collections::HashMap<usize, Seen>,
    /// Bone part under the mouse.
    hover: Option<(usize, Part)>,
    /// Weight brush: size on screen, how much one pass adds, and its switches.
    pub brush_radius: f32,
    pub brush_strength: f32,
    pub brush_remove: bool,
    pub brush_mirror: bool,
    pub brush_front: bool,
    stroke: Option<Pos2>,
    brush_at: Option<Pos2>,
    /// A key being dragged along the timeline: the frame it came from, the clip as it was, and whether only the selected bone's key moves.
    key_drag: Option<(i32, Clip, Option<usize>)>,
}

impl Default for RigUi {
    fn default() -> Self {
        RigUi {
            mode: RigMode::Off,
            bone: None,
            part: Part::Body,
            drag: None,
            clip: 0,
            frame: 0,
            playing: false,
            play_pos: 0.0,
            last_time: 0.0,
            auto_key: true,
            clipboard: Vec::new(),
            weight: 1.0,
            seen: Default::default(),
            hover: None,
            brush_radius: 26.0,
            brush_strength: 1.0,
            brush_remove: false,
            brush_mirror: true,
            brush_front: true,
            stroke: None,
            brush_at: None,
            key_drag: None,
        }
    }
}

impl RigUi {
    pub fn dragging(&self) -> bool {
        self.drag.is_some() || self.stroke.is_some()
    }
}

fn segment_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = if ab.length_sq() < 1e-6 { 0.0 } else { ((p - a).dot(ab) / ab.length_sq()).clamp(0.0, 1.0) };
    p.distance(a + ab * t)
}

impl App {
    fn rig_ref(&self) -> Option<&Rig> {
        self.objects.get(self.active).map(|o| &o.rig)
    }

    fn rig_mut(&mut self) -> Option<&mut Rig> {
        self.objects.get_mut(self.active).map(|o| &mut o.rig)
    }

    /// The active object's bones as they are shown: posed in pose mode, at rest otherwise.
    fn shown_bones(&self) -> Vec<(Vec3, Vec3)> {
        let Some(obj) = self.objects.get(self.active) else { return Vec::new() };
        if self.rig.mode == RigMode::Pose {
            obj.rig.posed_bones(&obj.pose)
        } else {
            obj.rig.bones.iter().map(|b| (b.head, b.tail)).collect()
        }
    }

    pub fn set_rig_mode(&mut self, mode: RigMode) {
        if self.busy() || self.objects.is_empty() {
            return;
        }
        if mode != RigMode::Off {
            // Rigging works on the whole object.
            self.set_mode(SelMode::Object);
            self.sel_objects = [self.active].into();
        }
        self.rig.playing = false;
        self.rig.mode = mode;
        self.rig.hover = None;
        if matches!(mode, RigMode::Pose | RigMode::Weights) {
            // Bones that hold nothing move nothing: start from automatic weights.
            let obj = &self.objects[self.active];
            if !obj.rig.is_empty() && obj.rig.unweighted(obj.mesh.positions.len()) == obj.mesh.positions.len() {
                self.rig_auto_weights(1);
                self.status = "No weights yet, so every vertex was given to its nearest bone. Adjust them in Weights.".into();
            }
            if mode == RigMode::Weights && self.rig.bone.is_none() {
                self.rig.bone = Some(0);
            }
        }
        if mode == RigMode::Pose {
            self.rig_apply_frame();
        } else {
            // Out of pose mode everything stands at rest again.
            for obj in &mut self.objects {
                obj.pose.clear();
            }
        }
    }

    /// Keep the rigs in step with their meshes. Called every frame.
    pub fn rig_sync(&mut self) {
        let active = self.active;
        let object_mode = self.sel_mode == SelMode::Object && self.rig.mode == RigMode::Off;
        self.rig.seen.retain(|&i, _| self.objects.get(i).is_some_and(|o| !o.rig.is_empty()));
        for (i, obj) in self.objects.iter_mut().enumerate().filter(|(_, o)| !o.rig.is_empty()) {
            let bones = obj.rig.bones.len();
            for clip in &mut obj.rig.clips {
                clip.tracks.resize(bones, Vec::new());
            }
            let hash = |rig: &Rig| rig.bones.iter().flat_map(|b| [b.head, b.tail]).flat_map(|p| p.to_array()).fold(bones as u64, |h, c| pixelmesh::mesh::mix(h, c.to_bits() as u64));
            let count = obj.mesh.positions.len();
            if let Some(seen) = self.rig.seen.get(&i) {
                let same_bones = seen.bones == hash(&obj.rig);
                if !obj.rig.weights.is_empty() && obj.rig.weights.len() != count {
                    // Vertices were added or removed: carry the weights over by position.
                    if seen.positions.len() == obj.rig.weights.len() {
                        obj.rig.remap_weights(&seen.positions, &obj.mesh.positions);
                    } else {
                        obj.rig.weights.resize(count, Vec::new());
                    }
                } else if object_mode && same_bones && seen.positions.len() == count && seen.positions != obj.mesh.positions {
                    // The whole object was moved, turned or resized: the skeleton goes with it.
                    if let Some(m) = pixelmesh::rig::fit_transform(&seen.positions, &obj.mesh.positions) {
                        let (scale, turn, _) = m.to_scale_rotation_translation();
                        obj.rig.transform(|p| m.transform_point3(p), turn, scale);
                    }
                }
            } else if !obj.rig.weights.is_empty() && obj.rig.weights.len() != count {
                obj.rig.weights.resize(count, Vec::new());
            }
            let bones_now = hash(&obj.rig);
            match self.rig.seen.get_mut(&i) {
                Some(seen) if seen.positions == obj.mesh.positions => seen.bones = bones_now,
                _ => {
                    self.rig.seen.insert(i, Seen { positions: obj.mesh.positions.clone(), bones: bones_now });
                }
            }
        }
        let Some(obj) = self.objects.get(active) else { return };
        if obj.rig.is_empty() {
            self.rig.bone = None;
            if matches!(self.rig.mode, RigMode::Pose | RigMode::Weights) {
                self.rig.mode = RigMode::Bones;
            }
            return;
        }
        if self.rig.bone.is_some_and(|b| b >= obj.rig.bones.len()) {
            self.rig.bone = None;
        }
        self.rig.clip = self.rig.clip.min(obj.rig.clips.len().saturating_sub(1));
    }

    // ------------------------------------------------------------ bones

    pub fn rig_add_bone(&mut self) {
        let Some(obj) = self.objects.get(self.active) else { return };
        // From the selected bone; with none selected, from the last one made.
        let parent = self.rig.bone.filter(|&b| b < obj.rig.bones.len()).or(obj.rig.bones.len().checked_sub(1));
        let (head, tail) = match parent {
            Some(p) => {
                let b = &obj.rig.bones[p];
                (b.tail, b.tail + (b.tail - b.head))
            }
            None => {
                // First bone: from the object's origin a third of the way up it.
                let height = obj.bounds().map_or(1.0, |(lo, hi)| (hi.y - lo.y).max(0.2));
                (obj.origin, obj.origin + Vec3::Y * (height / 3.0))
            }
        };
        self.push_undo();
        let rig = self.rig_mut().unwrap();
        let name = rig.unique_name(if parent.is_some() { "Bone" } else { "Root" });
        let bone = rig.add_bone(name, parent, head, tail);
        self.rig.bone = Some(bone);
        self.rig.part = Part::Tail;
        if self.rig.mode != RigMode::Bones {
            self.set_rig_mode(RigMode::Bones);
        }
        self.status = "Bone added. Drag its ends to place it, or draw the next one in the 3D view.".into();
    }

    pub fn rig_delete_bone(&mut self) {
        let Some(bone) = self.rig.bone else { return };
        self.push_undo();
        if let Some(rig) = self.rig_mut() {
            rig.remove_bone(bone);
        }
        self.rig.bone = None;
    }

    /// Mirror the skeleton left to right (see `Rig::symmetrize`), then the weights with it.
    pub fn rig_mirror_bones(&mut self) {
        let active = self.active;
        let Some(obj) = self.objects.get(active).filter(|o| !o.rig.is_empty()) else { return };
        let mirror = obj.mirror_plane();
        // How near the middle still counts as the middle: a little of the model's size.
        let slack = obj.bounds().map_or(0.02, |(lo, hi)| (hi - lo).max_element() * 0.02).max(1e-4);
        if !obj.rig.bones.iter().any(|b| pixelmesh::rig::mirror_name(&b.name).is_some()) && obj.rig.unsided(&mirror, slack).is_empty() {
            self.status = "Nothing to mirror: every bone sits on the middle of the object. Draw the bones of one side first.".into();
            return;
        }
        self.push_undo();
        let selected = self.rig.bone;
        let obj = &mut self.objects[active];
        // Bones off to one side are named for it first (Arm becomes Arm.L), so they can be paired.
        let named = obj.rig.name_sides(&mirror, slack);
        let (created, moved) = obj.rig.symmetrize(&mirror, selected);
        if created + moved + named == 0 {
            self.revert_last();
            self.status = "Both sides already match. Select a bone on the side to copy from to update the other side.".into();
            return;
        }
        // Vertices on the new bones' side take the mirrored weights, where the mesh is symmetric.
        let had_weights = obj.rig.unweighted(obj.mesh.positions.len()) < obj.mesh.positions.len();
        if had_weights && created > 0 {
            let positive = selected.and_then(|b| obj.rig.bones.get(b)).filter(|b| pixelmesh::rig::mirror_name(&b.name).is_some())
                .map_or_else(|| obj.rig.bones.iter().find(|b| pixelmesh::rig::mirror_name(&b.name).is_some()).is_some_and(|b| mirror.side((b.head + b.tail) * 0.5) >= 0.0), |b| mirror.side((b.head + b.tail) * 0.5) >= 0.0);
            let positions = obj.mesh.positions.clone();
            obj.rig.mirror_weights(&positions, &mirror, positive);
        }
        let renamed = if named > 0 { format!(" {named} named .L / .R for their side.") } else { String::new() };
        self.status = format!("Mirrored: {created} bone(s) added, {moved} moved to match.{renamed}{}", if had_weights && created > 0 { " Weights were mirrored too." } else { "" });
    }

    /// Copy the weights of one half of the mesh to the other, swapping left and right bones.
    pub fn rig_mirror_weights(&mut self) {
        let active = self.active;
        let Some(obj) = self.objects.get(active).filter(|o| !o.rig.is_empty()) else { return };
        let mirror = obj.mirror_plane();
        // Copy from the selected bone's side; with a middle bone (or none) selected, from the side the mirror faces.
        let positive = self.rig.bone.and_then(|b| obj.rig.bones.get(b)).filter(|b| pixelmesh::rig::mirror_name(&b.name).is_some()).is_none_or(|b| mirror.side((b.head + b.tail) * 0.5) >= 0.0);
        self.push_undo();
        let obj = &mut self.objects[active];
        let positions = obj.mesh.positions.clone();
        let missing = obj.rig.mirror_weights(&positions, &mirror, positive);
        self.status = if missing == 0 {
            "Weights copied to the other side, left and right bones swapped.".into()
        } else {
            format!("Weights copied to the other side. {missing} vertices have no mirror image and were left as they were.")
        };
    }

    /// A point inside the model under the mouse: half way between where the view ray enters
    /// and leaves the mesh, so a bone drawn over the model lands in the middle of it.
    fn depth_point(&self, rect: egui::Rect, pos: Pos2) -> Vec3 {
        let ray = self.camera.ray(rect, pos);
        let Some(obj) = self.objects.get(self.active) else { return Vec3::ZERO };
        let mesh = if obj.has_modifiers() { std::borrow::Cow::Owned(obj.modified().0) } else { std::borrow::Cow::Borrowed(&obj.mesh) };
        if let Some((near, far)) = mesh.raycast_span(ray.0, ray.1) {
            return ray.0 + ray.1 * ((near + far) * 0.5);
        }
        // Off the model: level with the selected bone, or the middle of the object.
        let anchor = self.rig.bone.and_then(|b| obj.rig.bones.get(b)).map(|b| b.tail).or(obj.bounds().map(|(lo, hi)| (lo + hi) * 0.5)).unwrap_or(obj.origin);
        plane_hit(anchor, self.camera.back(), ray)
    }

    /// Start a new bone whose tail follows the mouse. `from` = (parent, where it starts);
    /// without it the bone starts inside the model under the mouse and hangs off the nearest bone.
    fn rig_draw_bone(&mut self, rect: egui::Rect, press: Pos2, from: Option<(Option<usize>, Vec3)>, modal: bool, snap: bool) {
        let active = self.active;
        let (parent, mut head) = match from {
            Some(f) => f,
            None => {
                let head = self.depth_point(rect, press);
                (self.objects[active].rig.nearest_bone(head), head)
            }
        };
        if snap && from.is_none() {
            let step = self.grid_snap.max(1e-4);
            head = (head / step).round() * step;
        }
        if from.is_none() {
            // Started near the middle of the object: start exactly on it.
            let mirror = self.objects[active].mirror_plane();
            let off = mirror.side(head);
            if off.abs() < self.camera.units_per_pixel(rect, head) * 9.0 {
                head -= mirror.normal * off;
            }
        }
        self.push_undo();
        let rig = &mut self.objects[active].rig;
        let name = rig.unique_name(if rig.is_empty() { "Root" } else { "Bone" });
        let new = rig.add_bone(name, parent, head, head);
        self.rig.bone = Some(new);
        self.rig.part = Part::Tail;
        self.rig.drag = Some(RigDrag {
            kind: DragKind::Joints(vec![(new, true, head)]),
            start_mouse: self.camera.project(rect, head).unwrap_or(press),
            pivot: head, start_pose: Pose::REST, parent_rot: Quat::IDENTITY, modal, axis: None, bone_axes: [Vec3::X, Vec3::Y, Vec3::Z], new_bone: true, readout: String::new(),
        });
    }

    /// The bone that mostly moves the bit of the model under the mouse.
    fn bone_under_mesh(&self, rect: egui::Rect, pos: Pos2) -> Option<usize> {
        let obj = self.objects.get(self.active)?;
        let shown = obj.display_mesh();
        let (origin, dir) = self.camera.ray(rect, pos);
        let (face, t) = shown.raycast(origin, dir)?;
        let hit = origin + dir * t;
        let vertex = *shown.faces[face].verts.iter().min_by(|&&a, &&b| shown.positions[a as usize].distance(hit).total_cmp(&shown.positions[b as usize].distance(hit)))? as usize;
        if vertex < obj.mesh.positions.len() {
            obj.rig.main_bone(vertex)
        } else {
            // A mirrored or repeated copy: its weights come with the modifiers.
            let weights: Vec<Influences> = obj.modified().1;
            weights.get(vertex)?.iter().max_by(|a, b| a.1.total_cmp(&b.1)).map(|w| w.0 as usize)
        }
    }

    // ----------------------------------------------------------- brush

    /// One dab of the weight brush at a point of the 3D view.
    fn rig_stamp(&mut self, rect: egui::Rect, at: Pos2, remove: bool) {
        let active = self.active;
        let Some(bone) = self.rig.bone else {
            self.status = "Pick the bone to paint for: click it in the view or in the list.".into();
            return;
        };
        let (radius, strength, front, mirrored) = (self.rig.brush_radius, self.rig.brush_strength, self.rig.brush_front, self.rig.brush_mirror);
        let obj = &self.objects[active];
        let mut hits: Vec<(u32, f32)> = Vec::new();
        for (v, &p) in obj.mesh.positions.iter().enumerate() {
            let Some(sp) = self.camera.project(rect, p) else { continue };
            let d = sp.distance(at) / radius.max(1.0);
            if d > 1.0 {
                continue;
            }
            if front && obj.mesh.faces.len() <= 20_000 {
                // Hidden behind the model? Look from the eye (or, in a flat view, straight in) at the vertex.
                let (from, toward) = self.camera.ray(rect, sp);
                let reach = (p - from).dot(toward);
                if obj.mesh.raycast(from, toward).is_some_and(|(_, t)| t < reach - reach.abs().max(1.0) * 2e-3) {
                    continue;
                }
            }
            // Full strength over most of the brush, fading only at its rim.
            hits.push((v as u32, strength * (1.0 - d.powi(4)).clamp(0.0, 1.0)));
        }
        if hits.is_empty() {
            return;
        }
        let sign = if remove { -1.0 } else { 1.0 };
        let mirror = obj.mirror_plane();
        let images = if mirrored { pixelmesh::rig::mirror_vertices(&obj.mesh.positions, &mirror) } else { Vec::new() };
        let obj = &mut self.objects[active];
        let count = obj.mesh.positions.len();
        let partner = obj.rig.partner(bone);
        let painted: std::collections::HashSet<u32> = hits.iter().map(|h| h.0).collect();
        for &(v, amount) in &hits {
            obj.rig.add_weight(v, bone, sign * amount, count);
            // The same dab on the other side, for the bone's partner (or the bone itself, if it sits in the middle).
            if let Some(image) = images.get(v as usize).copied().flatten().filter(|&i| i != v as usize && !painted.contains(&(i as u32))) {
                obj.rig.add_weight(image as u32, partner.unwrap_or(bone), sign * amount, count);
            }
        }
    }

    /// Weights for every vertex from the nearest bones.
    pub fn rig_auto_weights(&mut self, influences: usize) {
        let active = self.active;
        if self.objects.get(active).is_none_or(|o| o.rig.is_empty()) {
            self.status = "Add some bones first.".into();
            return;
        }
        self.push_undo();
        let obj = &mut self.objects[active];
        obj.rig.auto_weights(&obj.mesh, influences);
        self.status = if influences <= 1 {
            "Weights: every vertex follows its nearest bone.".into()
        } else {
            "Weights: vertices near a joint are shared between the two nearest bones.".into()
        };
    }

    /// Give the selected vertices the chosen weight on the selected bone.
    pub fn rig_assign_weight(&mut self) {
        let (Some(bone), verts) = (self.rig.bone, self.active_verts()) else {
            self.status = "Choose a bone first.".into();
            return;
        };
        if verts.is_empty() || self.sel_mode == SelMode::Object {
            self.status = "Assign works on selected vertices: press Tab, select them, then Assign.".into();
            return;
        }
        let weight = self.rig.weight;
        self.push_undo();
        let obj = &mut self.objects[self.active];
        let count = obj.mesh.positions.len();
        obj.rig.set_weight(verts.iter().copied(), bone, weight, count);
        self.status = format!("{} vertices now follow {} with weight {:.2}.", verts.len(), obj.rig.bones[bone].name, weight);
    }

    /// Select the vertices a bone has any weight on.
    pub fn rig_select_weighted(&mut self) {
        let Some(bone) = self.rig.bone else { return };
        if self.sel_mode == SelMode::Object {
            self.set_rig_mode(RigMode::Off);
            self.set_mode(SelMode::Vertex);
        }
        let obj = &self.objects[self.active];
        let verts: std::collections::BTreeSet<u32> = (0..obj.mesh.positions.len()).filter(|&v| obj.rig.weight_of(v, bone) > 0.0).map(|v| v as u32).collect();
        self.set_mode(SelMode::Vertex);
        self.sel_verts = verts;
    }

    // -------------------------------------------------------- animation

    fn clip_ref(&self) -> Option<&Clip> {
        self.rig_ref()?.clips.get(self.rig.clip)
    }

    /// Show the current clip at the current frame.
    pub fn rig_apply_frame(&mut self) {
        let (clip, frame) = (self.rig.clip, self.rig.frame);
        let Some(obj) = self.objects.get_mut(self.active) else { return };
        obj.pose = match obj.rig.clips.get(clip) {
            Some(c) => c.pose_at(frame as f32),
            None => vec![Pose::REST; obj.rig.bones.len()],
        };
        obj.pose.resize(obj.rig.bones.len(), Pose::REST);
    }

    pub fn rig_set_frame(&mut self, frame: i32) {
        let length = self.clip_ref().map_or(0, |c| c.length);
        self.rig.frame = frame.clamp(0, length.max(0));
        self.rig.playing = false;
        self.rig_apply_frame();
    }

    pub fn rig_new_clip(&mut self, copy_current: bool) {
        let current = self.rig.clip;
        self.push_undo();
        let Some(rig) = self.rig_mut() else { return };
        let mut clip = match rig.clips.get(current).filter(|_| copy_current) {
            Some(c) => c.clone(),
            None => Clip::new("", rig.bones.len()),
        };
        let base = if copy_current { format!("{} copy", clip.name) } else { ["Idle", "Walk", "Run", "Attack", "Jump"].get(rig.clips.len()).copied().unwrap_or("Clip").to_string() };
        clip.name = (1..).map(|n| if n == 1 { base.clone() } else { format!("{base} {n}") }).find(|name| !rig.clips.iter().any(|c| c.name == *name)).unwrap();
        rig.clips.push(clip);
        self.rig.clip = self.objects[self.active].rig.clips.len() - 1;
        self.rig.frame = 0;
        if self.rig.mode == RigMode::Pose {
            self.rig_apply_frame();
        }
    }

    /// Key the current pose at the current frame: the selected bone, or every bone.
    pub fn rig_key(&mut self, all: bool) {
        let active = self.active;
        if self.objects.get(active).is_none_or(|o| o.rig.is_empty()) {
            return;
        }
        if self.objects[active].rig.clips.is_empty() {
            self.rig_new_clip(false);
        } else {
            self.push_undo();
        }
        let (clip, frame, selected) = (self.rig.clip, self.rig.frame, self.rig.bone);
        let obj = &mut self.objects[active];
        obj.pose.resize(obj.rig.bones.len(), Pose::REST);
        let bones: Vec<usize> = if all { (0..obj.rig.bones.len()).collect() } else { selected.into_iter().collect() };
        if bones.is_empty() {
            self.status = "Select a bone to key, or use Key all.".into();
            return;
        }
        for &b in &bones {
            obj.rig.clips[clip].set_key(b, frame, obj.pose[b], None);
        }
        self.status = format!("Keyed {} bone(s) at frame {frame}.", bones.len());
    }

    pub fn rig_delete_key(&mut self, all: bool) {
        let (clip, frame, selected) = (self.rig.clip, self.rig.frame, self.rig.bone);
        self.push_undo();
        let Some(rig) = self.rig_mut() else { return };
        let Some(c) = rig.clips.get_mut(clip) else { return };
        let bones: Vec<usize> = if all { (0..c.tracks.len()).collect() } else { selected.into_iter().collect() };
        let removed = bones.iter().filter(|&&b| c.remove_key(b, frame)).count();
        if removed == 0 {
            self.revert_last();
            self.status = "No key here to delete.".into();
        } else {
            self.rig_apply_frame();
        }
    }

    /// After a pose was changed by hand: write it to the clip if auto-key is on.
    fn rig_pose_changed(&mut self, bone: usize) {
        if !self.rig.auto_key {
            return;
        }
        let (clip, frame) = (self.rig.clip, self.rig.frame);
        let obj = &mut self.objects[self.active];
        if obj.rig.clips.is_empty() {
            let bones = obj.rig.bones.len();
            obj.rig.clips.push(Clip::new("Idle", bones));
        }
        let clip = clip.min(obj.rig.clips.len() - 1);
        if let Some(pose) = obj.pose.get(bone).copied() {
            obj.rig.clips[clip].set_key(bone, frame, pose, None);
        }
    }

    pub fn rig_copy_pose(&mut self) {
        let Some(obj) = self.objects.get(self.active) else { return };
        self.rig.clipboard = obj.rig.bones.iter().enumerate().map(|(i, b)| (b.name.clone(), obj.pose.get(i).copied().unwrap_or_default())).collect();
        self.status = "Pose copied. Go to another frame (or clip) and paste.".into();
    }

    /// Paste the copied pose, optionally flipped left to right, and key it if auto-key is on.
    pub fn rig_paste_pose(&mut self, mirrored: bool) {
        if self.rig.clipboard.is_empty() {
            self.status = "Copy a pose first.".into();
            return;
        }
        let active = self.active;
        if self.objects.get(active).is_none_or(|o| o.rig.is_empty()) {
            return;
        }
        self.push_undo();
        let clipboard = self.rig.clipboard.clone();
        let obj = &mut self.objects[active];
        let mirror_normal = obj.mirror_plane().normal;
        obj.pose.resize(obj.rig.bones.len(), Pose::REST);
        let mut pose = obj.pose.clone();
        for (name, p) in &clipboard {
            if let Some(i) = obj.rig.bones.iter().position(|b| b.name == *name) {
                pose[i] = *p;
            }
        }
        obj.pose = if mirrored { obj.rig.mirrored_pose(&pose, mirror_normal) } else { pose };
        for b in 0..self.objects[active].rig.bones.len() {
            self.rig_pose_changed(b);
        }
        self.status = if mirrored { "Pasted the pose flipped left to right (bones are paired by name: .L / .R, Left / Right).".into() } else { "Pose pasted.".into() };
    }

    pub fn rig_reset_pose(&mut self, only_selected: bool) {
        let active = self.active;
        let Some(count) = self.objects.get(active).map(|o| o.rig.bones.len()) else { return };
        self.push_undo();
        let bones: Vec<usize> = match self.rig.bone.filter(|_| only_selected) {
            Some(b) => vec![b],
            None => (0..count).collect(),
        };
        self.objects[active].pose.resize(count, Pose::REST);
        for b in bones {
            self.objects[active].pose[b] = Pose::REST;
            self.rig_pose_changed(b);
        }
    }

    /// Advance playback. Called every frame.
    pub fn rig_tick(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let dt = (now - self.rig.last_time).clamp(0.0, 0.25);
        self.rig.last_time = now;
        if !self.rig.playing || self.rig.mode != RigMode::Pose {
            self.rig.playing = false;
            return;
        }
        let clip_index = self.rig.clip;
        let Some(obj) = self.objects.get_mut(self.active) else { return };
        let Some(clip) = obj.rig.clips.get(clip_index) else {
            self.rig.playing = false;
            return;
        };
        let length = clip.length.max(1) as f64;
        self.rig.play_pos = (self.rig.play_pos + dt * clip.fps.max(1.0) as f64) % length;
        self.rig.frame = self.rig.play_pos.floor() as i32;
        obj.pose = clip.pose_at(self.rig.play_pos as f32);
        ctx.request_repaint();
    }

    pub fn rig_toggle_play(&mut self) {
        if self.clip_ref().is_none() {
            return;
        }
        self.rig.playing = !self.rig.playing;
        self.rig.play_pos = self.rig.frame as f64;
        if !self.rig.playing {
            self.rig_apply_frame();
        }
    }

    // --------------------------------------------------------- viewport

    /// The bone part under a point of the 3D view.
    fn pick_bone(&self, rect: egui::Rect, pos: Pos2) -> Option<(usize, Part)> {
        let mut best: Option<(f32, usize, Part)> = None;
        for (i, (head, tail)) in self.shown_bones().into_iter().enumerate() {
            let (Some(a), Some(b)) = (self.camera.project(rect, head), self.camera.project(rect, tail)) else { continue };
            // Ends win over the shaft, so short bones can still be grabbed by either end.
            let candidates = [(a.distance(pos) - 4.0, Part::Head, 10.0), (b.distance(pos) - 4.0, Part::Tail, 10.0), (segment_distance(pos, a, b), Part::Body, 7.0)];
            for (d, part, limit) in candidates {
                if d <= limit && best.is_none_or(|(bd, _, _)| d < bd) {
                    best = Some((d, i, part));
                }
            }
        }
        // In pose mode the whole bone is what gets posed.
        best.map(|(_, i, part)| (i, if self.rig.mode == RigMode::Pose { Part::Body } else { part }))
    }

    /// Rest-position joints that move together with a picked bone part: the part itself and
    /// any end of another bone sitting on the same spot (so chains stay connected).
    fn joints_for(&self, bone: usize, part: Part) -> Vec<(usize, bool, Vec3)> {
        let Some(rig) = self.rig_ref() else { return Vec::new() };
        let b = &rig.bones[bone];
        let points: Vec<Vec3> = match part {
            Part::Head => vec![b.head],
            Part::Tail => vec![b.tail],
            Part::Body => vec![b.head, b.tail],
        };
        let mut out = Vec::new();
        for (i, other) in rig.bones.iter().enumerate() {
            for (is_tail, p) in [(false, other.head), (true, other.tail)] {
                if points.iter().any(|q| q.distance(p) < 1e-4) {
                    out.push((i, is_tail, p));
                }
            }
        }
        out
    }

    fn start_rig_drag(&mut self, kind: DragKind, mouse: Pos2, modal: bool) {
        let Some(bone) = self.rig.bone else { return };
        let active = self.active;
        let Some(obj) = self.objects.get_mut(active) else { return };
        obj.pose.resize(obj.rig.bones.len(), Pose::REST);
        let posed = obj.rig.posed_bones(&obj.pose);
        let pivot = match &kind {
            DragKind::Joints(joints) => joints.first().map_or(Vec3::ZERO, |j| j.2),
            _ => posed[bone].0,
        };
        let (start_pose, parent_rot) = (obj.pose[bone], obj.rig.parent_rotation(bone, &obj.pose));
        // The bone's own axes as they stand in the pose.
        let bone_axes = obj.rig.bone_axes(bone).map(|a| parent_rot * start_pose.rot * a);
        self.push_undo();
        self.rig.playing = false;
        self.rig.drag = Some(RigDrag { kind, start_mouse: mouse, pivot, start_pose, parent_rot, modal, axis: None, bone_axes, new_bone: false, readout: String::new() });
    }

    /// Mouse and keys in the 3D view while a rig mode is on.
    pub fn rig_viewport(&mut self, ui: &egui::Ui, resp: &egui::Response, rect: egui::Rect, mouse: Option<Pos2>, mods: egui::Modifiers, keys: bool, snap: bool) {
        let key = |k: Key| keys && ui.input(|i| i.key_pressed(k) && !i.modifiers.command);
        let (primary_down, press) = ui.input(|i| (i.pointer.primary_down(), i.pointer.press_origin()));
        let active = self.active;
        if active >= self.objects.len() {
            return;
        }

        // ---- a drag in progress
        if let Some(mut drag) = self.rig.drag.take() {
            ui.ctx().request_repaint();
            if key(Key::Escape) || resp.clicked_by(PointerButton::Secondary) {
                self.revert_last();
                if drag.new_bone {
                    self.rig.bone = None;
                }
                if self.rig.mode == RigMode::Pose {
                    self.rig_apply_frame();
                }
                return;
            }
            // X / Y / Z hold the drag to an axis; pressing the same key again switches to the
            // bone's own axis (pose mode), and once more lets go.
            let own_axes = matches!(drag.kind, DragKind::Rotate | DragKind::Move);
            for (i, k) in [Key::X, Key::Y, Key::Z].into_iter().enumerate() {
                if key(k) {
                    drag.axis = match drag.axis {
                        Some((at, false)) if at == i && own_axes => Some((i, true)),
                        Some((at, _)) if at == i => None,
                        _ => Some((i, false)),
                    };
                }
            }
            let bone = self.rig.bone.unwrap_or(0);
            if let Some(mouse) = mouse {
                let back = self.camera.back();
                let hit = |p: Pos2| plane_hit(drag.pivot, back, self.camera.ray(rect, p));
                let axis = drag.axis_vec();
                let mut delta = match axis {
                    Some(axis) => axis * (line_param(drag.pivot, axis, self.camera.ray(rect, mouse)) - line_param(drag.pivot, axis, self.camera.ray(rect, drag.start_mouse))),
                    None => hit(mouse) - hit(drag.start_mouse),
                };
                let step = self.grid_snap.max(1e-4);
                let centre = self.camera.project(rect, drag.pivot).unwrap_or(drag.start_mouse);
                let obj = &mut self.objects[active];
                match &drag.kind {
                    DragKind::Joints(joints) => {
                        if snap {
                            // The grabbed joint lands on the grid; the rest keep their offsets from it.
                            let target = ((drag.pivot + delta) / step).round() * step;
                            delta = match axis {
                                Some(axis) => axis * (target - drag.pivot).dot(axis),
                                None => target - drag.pivot,
                            };
                        }
                        // Close to the middle of the object, the joint drops onto it: a spine drawn
                        // by eye ends up exactly central, so the two sides can mirror each other.
                        let mirror = obj.mirror_plane();
                        let off = mirror.side(drag.pivot + delta);
                        if drag.axis.is_none() && off.abs() < self.camera.units_per_pixel(rect, drag.pivot) * 9.0 {
                            delta -= mirror.normal * off;
                        }
                        for &(i, is_tail, start) in joints {
                            let b = &mut obj.rig.bones[i];
                            *(if is_tail { &mut b.tail } else { &mut b.head }) = start + delta;
                        }
                        drag.readout = if drag.new_bone { format!("New bone, length {:.3}", delta.length()) } else { format!("Move {:.3}, {:.3}, {:.3}", delta.x, delta.y, delta.z) };
                    }
                    DragKind::Rotate => {
                        let dir = |p: Pos2| (p.y - centre.y).atan2(p.x - centre.x);
                        // Screen Y runs down, so a clockwise drag is a negative turn about the axis facing the viewer.
                        let mut angle = -(dir(mouse) - dir(drag.start_mouse));
                        angle = (angle + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
                        let axis = axis.map_or(back, |a| if a.dot(back) < 0.0 { -a } else { a });
                        if snap {
                            let step = 15f32.to_radians();
                            angle = (angle / step).round() * step;
                        }
                        let turn = Quat::from_axis_angle(axis, angle);
                        obj.pose[bone].rot = (drag.parent_rot.inverse() * turn * drag.parent_rot * drag.start_pose.rot).normalize();
                        drag.readout = format!("Rotate {:+.1}°", angle.to_degrees());
                    }
                    DragKind::Move => {
                        if snap {
                            delta = (delta / step).round() * step;
                        }
                        obj.pose[bone].pos = drag.start_pose.pos + drag.parent_rot.inverse() * delta;
                        drag.readout = format!("Move {:.3}, {:.3}, {:.3}", delta.x, delta.y, delta.z);
                    }
                    DragKind::Scale => {
                        let mut s = (mouse.distance(centre) / drag.start_mouse.distance(centre).max(1.0)).max(0.01);
                        if snap {
                            s = ((s / 0.1).round() * 0.1).max(0.1);
                        }
                        obj.pose[bone].scale = match drag.axis {
                            // Along one axis only: stretch and squash.
                            Some((i, _)) => {
                                let mut scale = drag.start_pose.scale;
                                scale[i] *= s;
                                scale
                            }
                            None => drag.start_pose.scale * s,
                        };
                        drag.readout = format!("Scale ×{s:.2}");
                    }
                }
            }
            let done = if drag.modal { resp.clicked_by(PointerButton::Primary) || key(Key::Enter) } else { !primary_down };
            if done {
                if drag.new_bone {
                    let b = &self.objects[active].rig.bones[bone];
                    let (name, parent, length) = (b.name.clone(), b.parent, b.head.distance(b.tail));
                    let on_screen = self.camera.project(rect, b.head).zip(self.camera.project(rect, b.tail)).map_or(0.0, |(a, b)| a.distance(b));
                    if on_screen < 6.0 || length < 1e-4 {
                        // Too short to be a bone: it was a stray click.
                        self.revert_last();
                        self.rig.bone = None;
                    } else {
                        let parent = parent.map(|p| self.objects[active].rig.bones[p].name.clone());
                        self.status = match parent {
                            Some(p) => format!("{name} added under {p}. Rename it or change its parent in the list; Shift+drag from a bone grows the next one."),
                            None => format!("{name} added. Draw the next bone, or Shift+drag from this one to grow a chain."),
                        };
                    }
                } else if !matches!(drag.kind, DragKind::Joints(_)) {
                    self.rig_pose_changed(bone);
                }
            } else {
                self.rig.drag = Some(drag);
            }
            return;
        }

        let hover = mouse.filter(|m| rect.contains(*m) && resp.hovered());
        self.rig.hover = hover.and_then(|m| self.pick_bone(rect, m));
        self.rig.brush_at = hover.filter(|_| self.rig.mode == RigMode::Weights);

        // ---- a brush stroke in progress
        if self.rig.mode == RigMode::Weights {
            if let Some(last) = self.rig.stroke {
                if !primary_down {
                    self.rig.stroke = None;
                } else if let Some(m) = mouse.filter(|m| m.distance(last) >= (self.rig.brush_radius * 0.3).max(2.0)) {
                    self.rig_stamp(rect, m, self.rig.brush_remove != mods.command);
                    self.rig.stroke = Some(m);
                }
                ui.ctx().request_repaint();
                return;
            }
        } else {
            self.rig.stroke = None;
        }

        // ---- keys
        if resp.hovered() {
            if let (Some(mouse), Some(selected)) = (hover, self.rig.bone) {
                match self.rig.mode {
                    RigMode::Bones => {
                        if key(Key::G) {
                            let joints = self.joints_for(selected, self.rig.part);
                            self.start_rig_drag(DragKind::Joints(joints), mouse, true);
                        } else if key(Key::E) {
                            // A new bone from the selected one's tail, its own tail following the mouse.
                            let tail = self.objects[active].rig.bones[selected].tail;
                            self.rig_draw_bone(rect, mouse, Some((Some(selected), tail)), true, snap);
                        } else if key(Key::X) || key(Key::Delete) || key(Key::Backspace) {
                            self.rig_delete_bone();
                        }
                    }
                    RigMode::Pose => {
                        let alt = mods.alt;
                        for (k, kind) in [(Key::R, 0), (Key::G, 1), (Key::S, 2)] {
                            if !key(k) {
                                continue;
                            }
                            if alt {
                                // Alt+R / G / S: put that part of the pose back to rest.
                                self.push_undo();
                                let obj = &mut self.objects[active];
                                obj.pose.resize(obj.rig.bones.len(), Pose::REST);
                                match kind {
                                    0 => obj.pose[selected].rot = Quat::IDENTITY,
                                    1 => obj.pose[selected].pos = Vec3::ZERO,
                                    _ => obj.pose[selected].scale = Vec3::ONE,
                                }
                                self.rig_pose_changed(selected);
                            } else {
                                let kind = [DragKind::Rotate, DragKind::Move, DragKind::Scale].into_iter().nth(kind).unwrap();
                                self.start_rig_drag(kind, mouse, true);
                            }
                        }
                    }
                    RigMode::Weights | RigMode::Off => {}
                }
            }
            match self.rig.mode {
                RigMode::Pose => {
                    if key(Key::I) {
                        if mods.alt {
                            self.rig_delete_key(mods.shift);
                        } else {
                            self.rig_key(mods.shift);
                        }
                    } else if key(Key::Space) {
                        self.rig_toggle_play();
                    } else if key(Key::ArrowLeft) {
                        self.rig_set_frame(self.rig.frame - 1);
                    } else if key(Key::ArrowRight) {
                        self.rig_set_frame(self.rig.frame + 1);
                    }
                }
                RigMode::Weights => {
                    if key(Key::OpenBracket) {
                        self.rig.brush_radius = (self.rig.brush_radius / 1.25).max(4.0);
                    } else if key(Key::CloseBracket) {
                        self.rig.brush_radius = (self.rig.brush_radius * 1.25).min(300.0);
                    }
                }
                _ => {}
            }
        }
        if self.rig.drag.is_some() {
            return;
        }

        // ---- mouse
        let pressed_on = press.and_then(|p| self.pick_bone(rect, p).map(|hit| (p, hit)));
        match self.rig.mode {
            RigMode::Bones => {
                if resp.drag_started_by(PointerButton::Primary) && !mods.alt {
                    match (pressed_on, press) {
                        (Some((start, (bone, part))), _) if mods.shift => {
                            // Shift+drag from a bone: grow a child from its tail (or a sibling from its head).
                            let b = &self.objects[active].rig.bones[bone];
                            let from = if part == Part::Head { (b.parent, b.head) } else { (Some(bone), b.tail) };
                            self.rig_draw_bone(rect, start, Some(from), false, snap);
                        }
                        (Some((start, (bone, part))), _) => {
                            self.rig.bone = Some(bone);
                            self.rig.part = part;
                            let joints = self.joints_for(bone, part);
                            self.start_rig_drag(DragKind::Joints(joints), start, false);
                        }
                        // On nothing: draw a new bone, starting inside the model under the mouse.
                        (None, Some(start)) => self.rig_draw_bone(rect, start, None, false, snap),
                        _ => {}
                    }
                } else if resp.clicked_by(PointerButton::Primary) {
                    match self.rig.hover {
                        Some((bone, part)) => {
                            self.rig.bone = Some(bone);
                            self.rig.part = part;
                        }
                        None => self.rig.bone = None,
                    }
                }
            }
            RigMode::Pose => {
                if resp.drag_started_by(PointerButton::Primary) && !mods.alt {
                    // Drag a bone, or the part of the model it moves, to turn it.
                    let bone = pressed_on.map(|(_, hit)| hit.0).or_else(|| press.and_then(|p| self.bone_under_mesh(rect, p)));
                    if let (Some(bone), Some(start)) = (bone, press) {
                        self.rig.bone = Some(bone);
                        self.rig.part = Part::Body;
                        self.start_rig_drag(DragKind::Rotate, start, false);
                    }
                } else if resp.clicked_by(PointerButton::Primary) {
                    self.rig.bone = self.rig.hover.map(|h| h.0).or_else(|| hover.and_then(|m| self.bone_under_mesh(rect, m)));
                }
            }
            RigMode::Weights => {
                let remove = self.rig.brush_remove != mods.command;
                if resp.drag_started_by(PointerButton::Primary) && !mods.alt {
                    if let Some(start) = press {
                        self.push_undo();
                        self.rig_stamp(rect, start, remove);
                        self.rig.stroke = Some(start);
                    }
                } else if resp.clicked_by(PointerButton::Primary) {
                    // A click on a bone (or Alt+click on the model) chooses the bone to paint for; any other click is a dab.
                    let pick = self.rig.hover.map(|h| h.0).or_else(|| hover.filter(|_| mods.alt).and_then(|m| self.bone_under_mesh(rect, m)));
                    if let Some(bone) = pick {
                        self.rig.bone = Some(bone);
                    } else if let Some(m) = hover.filter(|_| !mods.alt) {
                        self.push_undo();
                        self.rig_stamp(rect, m, remove);
                    }
                }
            }
            RigMode::Off => {}
        }
    }

    /// Hint line for the bottom of the 3D view while rigging.
    pub fn rig_hint(&self) -> Option<String> {
        if let Some(d) = &self.rig.drag {
            let axis = d.axis_label();
            let own = if matches!(d.kind, DragKind::Rotate | DragKind::Move) { " (again: the bone's own)" } else { "" };
            return Some(if d.modal {
                format!("{}{axis}   [X/Y/Z] axis{own}   [Ctrl] flip snap   [Click/Enter] confirm   [Esc] cancel", d.readout)
            } else {
                format!("{}{axis}   [X/Y/Z] axis   [Ctrl] flip snap   [Esc] cancel", d.readout)
            });
        }
        let empty = self.objects.get(self.active).is_none_or(|o| o.rig.is_empty());
        match self.rig.mode {
            RigMode::Bones if empty => Some("Bones: drag over the model to draw the first bone, from its joint to its tip".into()),
            RigMode::Bones => Some("Bones: drag on empty space to draw one · drag an end to move it · Shift+drag (or E): child · X delete".into()),
            RigMode::Weights => Some("Weights: paint what follows the chosen bone · Ctrl removes · click a bone to choose it · [ ] size".into()),
            RigMode::Pose => Some("Pose: drag a bone or the model to turn it · R / G / S · Alt+R/G/S reset · I key · Space play".into()),
            RigMode::Off => None,
        }
    }

    /// Bones (and, with a bone chosen, its weights) drawn over the 3D view.
    pub fn rig_overlay(&self, painter: &egui::Painter, rect: egui::Rect) {
        let Some(obj) = self.objects.get(self.active).filter(|o| o.visible && !o.rig.is_empty()) else { return };
        let editing_weights = self.sel_mode != SelMode::Object;
        if self.rig.mode == RigMode::Off && !editing_weights {
            return;
        }
        let painter = painter.with_clip_rect(rect);
        let painting = self.rig.mode == RigMode::Weights;
        // Weights of the selected bone as dots on the vertices: blue (a little) to red (all).
        if let (Some(bone), true) = (self.rig.bone, matches!(self.rig.mode, RigMode::Bones | RigMode::Weights) || editing_weights) {
            if obj.mesh.positions.len() <= 6000 {
                let size = if painting { 5.0 } else { 4.0 };
                let any_weights = obj.rig.weights.iter().any(|w| !w.is_empty());
                for (v, &p) in obj.mesh.positions.iter().enumerate() {
                    let Some(sp) = self.camera.project(rect, p) else { continue };
                    let w = obj.rig.weight_of(v, bone);
                    if w > 0.0 {
                        let colour = Color32::from_rgb((255.0 * w) as u8, (30.0 + 200.0 * (1.0 - (2.0 * w - 1.0).abs())) as u8, (255.0 * (1.0 - w)) as u8);
                        painter.circle_filled(sp, size, colour);
                        painter.circle_stroke(sp, size, Stroke::new(1.0, Color32::BLACK));
                    } else if obj.rig.weights.get(v).is_none_or(|w| w.is_empty()) {
                        if !any_weights {
                            continue; // nothing is weighted yet: no need to flag every vertex
                        }
                        // Not held by any bone.
                        painter.circle_stroke(sp, 3.5, Stroke::new(1.2, Color32::WHITE));
                    } else if painting {
                        // Held by other bones: a small dark dot shows there is a vertex to paint.
                        painter.circle_filled(sp, 2.5, Color32::from_rgb(40, 44, 52));
                        painter.circle_stroke(sp, 2.5, Stroke::new(1.0, Color32::from_gray(150)));
                    }
                }
            }
        }
        let faint = self.rig.mode == RigMode::Off || painting;
        let partner = self.rig.bone.and_then(|b| obj.rig.partner(b));
        for (i, (head, tail)) in self.shown_bones().into_iter().enumerate() {
            let (Some(a), Some(b)) = (self.camera.project(rect, head), self.camera.project(rect, tail)) else { continue };
            let selected = self.rig.bone == Some(i);
            let hovered = self.rig.drag.is_none() && self.rig.hover.is_some_and(|h| h.0 == i);
            let colour = if selected {
                ACCENT
            } else if hovered {
                Color32::WHITE
            } else if faint {
                Color32::from_rgba_unmultiplied(230, 235, 245, 120)
            } else if partner == Some(i) {
                // The selected bone's other half.
                Color32::from_rgb(255, 210, 160)
            } else {
                Color32::from_rgb(215, 222, 235)
            };
            // A tapered shaft: thick at the head, thin at the tail, so the direction reads at a glance.
            let side = (b - a).rot90().normalized() * ((b - a).length() * 0.09).clamp(3.5, 9.0);
            if (b - a).length() > 6.0 {
                let shoulder = a + (b - a) * 0.14;
                let shape = vec![a, shoulder + side, b, shoulder - side];
                painter.add(egui::Shape::convex_polygon(shape.clone(), colour.gamma_multiply(if hovered && !selected { 0.6 } else { 0.45 }), Stroke::new(1.5, Color32::from_black_alpha(200))));
                painter.add(egui::Shape::closed_line(shape, Stroke::new(if hovered { 1.8 } else { 1.0 }, colour)));
            }
            let hot = |part: Part| self.rig.mode == RigMode::Bones && ((selected && (self.rig.part == part || self.rig.part == Part::Body)) || (hovered && self.rig.hover.is_some_and(|h| h.1 == part)));
            for (p, part, r) in [(a, Part::Head, 4.5), (b, Part::Tail, 3.5)] {
                let grab = hovered && self.rig.mode == RigMode::Bones && self.rig.hover.is_some_and(|h| h.1 == part);
                painter.circle_filled(p, if grab { r + 2.0 } else { r }, if hot(part) { Color32::WHITE } else { colour });
                painter.circle_stroke(p, if grab { r + 2.0 } else { r }, Stroke::new(1.0, Color32::BLACK));
            }
            // Names: always for the selected and hovered bone; for every bone while building a small skeleton.
            if selected || hovered || (self.rig.mode == RigMode::Bones && obj.rig.bones.len() <= 24) {
                let at = a.lerp(b, 0.5) + egui::vec2(8.0, -8.0);
                let text_colour = if selected || hovered { Color32::WHITE } else { Color32::from_gray(190) };
                painter.text(at + egui::vec2(1.0, 1.0), egui::Align2::LEFT_BOTTOM, &obj.rig.bones[i].name, egui::FontId::proportional(12.0), Color32::from_black_alpha(220));
                painter.text(at, egui::Align2::LEFT_BOTTOM, &obj.rig.bones[i].name, egui::FontId::proportional(12.0), text_colour);
            }
        }
        // A new parent link, drawn while a bone hangs off a bone it does not touch.
        if self.rig.mode == RigMode::Bones {
            let bones = self.shown_bones();
            for (i, b) in obj.rig.bones.iter().enumerate() {
                let Some(p) = b.parent.filter(|&p| p < bones.len() && bones[p].1.distance(bones[i].0) > 1e-4) else { continue };
                if let (Some(from), Some(to)) = (self.camera.project(rect, bones[p].1), self.camera.project(rect, bones[i].0)) {
                    painter.extend(egui::Shape::dashed_line(&[from, to], Stroke::new(1.0, Color32::from_gray(170)), 4.0, 4.0));
                }
            }
        }
        // The brush.
        if let (Some(at), true) = (self.rig.brush_at, painting && self.rig.drag.is_none()) {
            painter.circle_stroke(at, self.rig.brush_radius, Stroke::new(2.5, Color32::from_black_alpha(160)));
            painter.circle_stroke(at, self.rig.brush_radius, Stroke::new(1.2, if self.rig.brush_remove { Color32::from_rgb(120, 170, 255) } else { Color32::WHITE }));
        }
    }

    // ---------------------------------------------------------- panels

    /// The Rig card in the side panel.
    pub fn rig_card(&mut self, ui: &mut egui::Ui) {
        let active = self.active;
        if active >= self.objects.len() {
            ui.label(RichText::new("No object.").color(MUTED));
            return;
        }
        let width = ((ui.available_width() - 8.0) / 3.0).floor();
        let has_bones = !self.objects[active].rig.is_empty();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let bones = self.tile(ui, Icon::Bone, "1 Bones", self.rig.mode == RigMode::Bones, width)
                .on_hover_text("Build the skeleton of the active object: drag in the 3D view to draw bones inside the model.\nClick again to go back to modelling.");
            if bones.clicked() {
                self.set_rig_mode(if self.rig.mode == RigMode::Bones { RigMode::Off } else { RigMode::Bones });
            }
            ui.add_enabled_ui(has_bones, |ui| {
                let weights = self.tile(ui, Icon::Pencil, "2 Weights", self.rig.mode == RigMode::Weights, width)
                    .on_hover_text("Paint which vertices follow which bone. Weights are filled in automatically the first time.\nClick again to go back to modelling.")
                    .on_disabled_hover_text("Draw a bone first");
                if weights.clicked() {
                    self.set_rig_mode(if self.rig.mode == RigMode::Weights { RigMode::Off } else { RigMode::Weights });
                }
                let pose = self.tile(ui, Icon::Pose, "3 Pose", self.rig.mode == RigMode::Pose, width)
                    .on_hover_text("Pose the skeleton and set keys on the timeline under the 3D view.\nClick again to go back to modelling.")
                    .on_disabled_hover_text("Draw a bone first");
                if pose.clicked() {
                    self.set_rig_mode(if self.rig.mode == RigMode::Pose { RigMode::Off } else { RigMode::Pose });
                }
            });
        });
        if !has_bones {
            let text = if self.rig.mode == RigMode::Bones { "Drag over the model in the 3D view to draw the first bone. It is placed in the middle of the model." } else { "No bones yet. Click Bones, then drag over the model to draw them." };
            ui.label(RichText::new(text).size(10.5).color(MUTED));
            return;
        }

        // ---- the skeleton as a tree
        let (tree, counts, names): (Vec<(usize, usize)>, Vec<usize>, Vec<String>) = {
            let rig = &self.objects[active].rig;
            // With a mirror or array on, the copies count too: they are what the other side's bones hold.
            let counts = if self.objects[active].has_modifiers() { Rig { weights: self.objects[active].modified().1, bones: rig.bones.clone(), clips: Vec::new() }.vertex_counts() } else { rig.vertex_counts() };
            (rig.tree(), counts, rig.bones.iter().map(|b| b.name.clone()).collect())
        };
        let any_weights = counts.iter().any(|&c| c > 0);
        egui::Frame::new().fill(Color32::from_rgb(24, 26, 30)).corner_radius(4.0).inner_margin(2.0).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt("rig-tree").max_height(112.0).min_scrolled_height(112.0).auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for &(bone, depth) in &tree {
                    let (row, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), Sense::click());
                    let selected = self.rig.bone == Some(bone);
                    if selected {
                        ui.painter().rect_filled(row, 3.0, Color32::from_rgb(150, 88, 24));
                    } else if resp.hovered() || self.rig.hover.is_some_and(|h| h.0 == bone) {
                        ui.painter().rect_filled(row, 3.0, Color32::from_rgb(52, 56, 64));
                    }
                    let x = row.left() + 6.0 + depth.min(12) as f32 * 10.0;
                    if depth > 0 {
                        ui.painter().line_segment([egui::pos2(x - 7.0, row.top() + 2.0), egui::pos2(x - 7.0, row.center().y)], Stroke::new(1.0, Color32::from_gray(90)));
                        ui.painter().line_segment([egui::pos2(x - 7.0, row.center().y), egui::pos2(x - 2.0, row.center().y)], Stroke::new(1.0, Color32::from_gray(90)));
                    }
                    ui.painter().with_clip_rect(row.with_max_x(row.right() - 40.0)).text(egui::pos2(x, row.center().y), egui::Align2::LEFT_CENTER, &names[bone], egui::FontId::proportional(12.0), if selected { Color32::WHITE } else { Color32::from_gray(210) });
                    // How many vertices follow the bone: 0 stands out, since such a bone moves nothing.
                    if any_weights {
                        let empty = counts[bone] == 0;
                        ui.painter().text(egui::pos2(row.right() - 5.0, row.center().y), egui::Align2::RIGHT_CENTER, format!("{} v", counts[bone]), egui::FontId::proportional(10.0), if empty { Color32::from_rgb(255, 170, 110) } else { MUTED });
                    }
                    if resp.clicked() {
                        self.rig.bone = Some(bone);
                        self.rig.part = Part::Body;
                    }
                    resp.on_hover_text("Number on the right: vertices that follow this bone");
                }
            });
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui.small_button("Add").on_hover_text("Add a bone from the tail of the selected bone. Drawing in the 3D view is usually quicker: drag on empty space, or Shift+drag from a bone.").clicked() {
                self.rig_add_bone();
            }
            if ui.add_enabled(self.rig.bone.is_some(), egui::Button::new("Delete").small()).on_hover_text("Remove the bone. Its children and its vertices go to its parent.  (X)").clicked() {
                self.rig_delete_bone();
            }
            if ui.small_button("Mirror bones").on_hover_text("Make the other side. Every bone off to one side gets a mirrored partner across the object's origin (the same plane as the Mirror X modifier), and both are named for their side: Arm becomes Arm.L and Arm.R.\nPartners that already exist are moved to match the side of the selected bone. Weights are mirrored for new bones.").clicked() {
                self.rig_mirror_bones();
            }
        });
        if let Some(bone) = self.rig.bone.filter(|&b| b < names.len()) {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Name").color(MUTED));
                let mut name = names[bone].clone();
                let r = ui.add(egui::TextEdit::singleline(&mut name).desired_width(96.0))
                    .on_hover_text("End left and right bones in .L and .R (or use Left / Right): Mirror bones, mirrored painting and Paste mirrored pair them by name.");
                if r.gained_focus() {
                    self.push_undo();
                }
                if r.changed() && !name.is_empty() {
                    self.objects[active].rig.bones[bone].name = name;
                }
                // One click to put a side on the name.
                let sided = pixelmesh::rig::mirror_name(&names[bone]).is_some();
                for side in [".L", ".R"] {
                    if ui.add_enabled(!sided, egui::Button::new(side).small()).on_hover_text("Add this side to the name").clicked() {
                        self.push_undo();
                        let rig = &mut self.objects[active].rig;
                        rig.bones[bone].name = rig.unique_name(&format!("{}{side}", names[bone]));
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Parent").color(MUTED));
                let parent = self.objects[active].rig.bones[bone].parent;
                let mut choice = parent;
                egui::ComboBox::from_id_salt("rig-parent").selected_text(parent.and_then(|p| names.get(p).cloned()).unwrap_or("none".into())).width(110.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut choice, None, "none");
                    for (i, name) in names.iter().enumerate() {
                        if i != bone && !self.objects[active].rig.would_loop(bone, i) {
                            ui.selectable_value(&mut choice, Some(i), name);
                        }
                    }
                });
                if choice != parent {
                    self.push_undo();
                    self.objects[active].rig.bones[bone].parent = choice;
                }
            });
        }

        // ---- weights
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("Weights").color(MUTED)).on_hover_text("Which bones each vertex follows. With a bone chosen, its vertices show as dots in the 3D view: red follows it fully, green half, blue a little, white rings follow nothing.");
            if ui.small_button("Rigid").on_hover_text("Automatic: every vertex follows its single nearest bone. Parts move as solid pieces: crisp, and usually right for blocky pixel-art models.").clicked() {
                self.rig_auto_weights(1);
            }
            if ui.small_button("Soft").on_hover_text("Automatic: vertices near a joint are shared between the two nearest bones, so the mesh bends there instead of creasing.").clicked() {
                self.rig_auto_weights(2);
            }
            if ui.small_button("Mirror").on_hover_text("Copy the weights of one half of the model onto the other, swapping left and right bones. Copies from the selected bone's side.").clicked() {
                self.rig_mirror_weights();
            }
        });
        if self.rig.mode == RigMode::Weights {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(RichText::new("Brush").color(MUTED));
                ui.add(egui::DragValue::new(&mut self.rig.brush_radius).speed(0.5).range(4.0..=300.0).max_decimals(0).suffix(" px")).on_hover_text("Brush size  ·  [ and ]");
                ui.add(egui::DragValue::new(&mut self.rig.brush_strength).speed(0.01).range(0.05..=1.0).max_decimals(2)).on_hover_text("How much one pass adds. 1 = the vertex follows the bone completely at once (solid pieces); lower builds up soft blends.");
                ui.selectable_value(&mut self.rig.brush_remove, false, "Add");
                ui.selectable_value(&mut self.rig.brush_remove, true, "Remove").on_hover_text("Take the bone's hold away again. Holding Ctrl while painting does the opposite of what is chosen here.");
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.rig.brush_mirror, "Both sides").on_hover_text("Paint the mirrored vertex too, for the bone's partner on the other side (Arm.L / Arm.R) or the same bone if it sits in the middle.");
                ui.checkbox(&mut self.rig.brush_front, "Front only").on_hover_text("Leave vertices hidden behind the model alone. Untick to paint straight through.");
            });
        } else {
            ui.horizontal(|ui| {
                let editing = self.sel_mode != SelMode::Object;
                ui.add(egui::DragValue::new(&mut self.rig.weight).speed(0.01).range(0.0..=1.0).max_decimals(2)).on_hover_text("Weight to assign: 1 = follows the chosen bone completely, 0 = not at all");
                if ui.add_enabled(editing && self.rig.bone.is_some(), egui::Button::new("Assign").small())
                    .on_hover_text("Give the selected vertices this weight on the chosen bone. Their other bones share what is left.")
                    .on_disabled_hover_text("For exact numbers: press Tab, select vertices (or faces), choose a bone above, then Assign. Painting in Weights is usually quicker.")
                    .clicked()
                {
                    self.rig_assign_weight();
                }
                if ui.add_enabled(self.rig.bone.is_some(), egui::Button::new("Select").small()).on_hover_text("Select the vertices that follow the chosen bone (switches to vertex mode)").clicked() {
                    self.rig_select_weighted();
                }
            });
        }
        let obj = &self.objects[active];
        let loose = if obj.rig.weights.is_empty() { obj.mesh.positions.len() } else { obj.rig.unweighted(obj.mesh.positions.len()) };
        if loose > 0 && any_weights {
            ui.label(RichText::new(format!("{loose} of {} vertices follow no bone yet (white rings).", obj.mesh.positions.len())).size(10.5).color(Color32::from_rgb(255, 200, 130)));
        }
        // With Mirror X on, the mirrored half needs bones of its own to move like a mirror image.
        if obj.mirror[0] {
            let mirror = obj.mirror_plane();
            let slack = obj.bounds().map_or(0.02, |(lo, hi)| (hi - lo).max_element() * 0.02).max(1e-4);
            let alone = (0..obj.rig.bones.len()).filter(|&i| mirror.side((obj.rig.bones[i].head + obj.rig.bones[i].tail) * 0.5).abs() > slack && obj.rig.partner(i).is_none()).count();
            if alone > 0 {
                ui.label(RichText::new(format!("Mirror X is on, but {alone} bone(s) have no partner on the other side, so the mirrored half copies their movement instead of mirroring it. Press Mirror bones.")).size(10.5).color(Color32::from_rgb(255, 200, 130)));
            }
        }
        let idle: Vec<&str> = if any_weights { counts.iter().zip(&names).filter(|(c, _)| **c == 0).map(|(_, n)| n.as_str()).collect() } else { Vec::new() };
        if !idle.is_empty() && idle.len() < names.len() {
            let list = if idle.len() <= 3 { idle.join(", ") } else { format!("{} bones", idle.len()) };
            ui.label(RichText::new(format!("{list}: no vertices follow {}. Paint some, or press Rigid.", if idle.len() == 1 { "it" } else { "them" })).size(10.5).color(Color32::from_rgb(255, 200, 130)));
        }
    }

    /// The timeline under the 3D view, shown in pose mode.
    pub fn timeline_panel(&mut self, ui: &mut egui::Ui) {
        let active = self.active;
        let Some(obj) = self.objects.get(active) else { return };
        let names: Vec<String> = obj.rig.clips.iter().map(|c| c.name.clone()).collect();
        let has_clip = !names.is_empty();
        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.label(RichText::new("Clip").color(MUTED));
            let before = self.rig.clip;
            egui::ComboBox::from_id_salt("rig-clip").selected_text(names.get(self.rig.clip).cloned().unwrap_or("none".into())).width(90.0).show_ui(ui, |ui| {
                for (i, name) in names.iter().enumerate() {
                    ui.selectable_value(&mut self.rig.clip, i, name);
                }
            });
            if self.rig.clip != before {
                self.rig_set_frame(0);
            }
            if ui.small_button("New").on_hover_text("A new, empty clip").clicked() {
                self.rig_new_clip(false);
            }
            if !has_clip {
                ui.label(RichText::new("Make a clip, pose a bone, and the pose is keyed at the current frame.").color(MUTED));
                return;
            }
            if ui.small_button("Copy").on_hover_text("Duplicate this clip as a starting point for another").clicked() {
                self.rig_new_clip(true);
            }
            if ui.small_button("Delete").clicked() {
                self.push_undo();
                let clip = self.rig.clip;
                self.objects[active].rig.clips.remove(clip);
                self.rig.clip = clip.saturating_sub(1);
                self.rig_set_frame(0);
                return;
            }
            let clip_index = self.rig.clip;
            let mut started = false;
            {
                let clip = &self.objects[active].rig.clips[clip_index];
                let (mut name, mut length, mut fps) = (clip.name.clone(), clip.length, clip.fps);
                let r = ui.add(egui::TextEdit::singleline(&mut name).desired_width(80.0)).on_hover_text("Clip name: this is what the animation is called in Unity");
                started |= r.gained_focus();
                ui.label(RichText::new("Frames").color(MUTED));
                let r = ui.add(egui::DragValue::new(&mut length).range(1..=10_000)).on_hover_text("Last frame of the clip. For a loop, make the last frame's pose the same as frame 0.");
                started |= r.drag_started() || r.gained_focus();
                ui.label(RichText::new("FPS").color(MUTED));
                let r = ui.add(egui::DragValue::new(&mut fps).range(1.0..=120.0).max_decimals(0));
                started |= r.drag_started() || r.gained_focus();
                if started {
                    self.push_undo();
                }
                let clip = &mut self.objects[active].rig.clips[clip_index];
                if !name.is_empty() {
                    clip.name = name;
                }
                (clip.length, clip.fps) = (length, fps);
            }
            ui.separator();
            if ui.button(if self.rig.playing { "Pause" } else { "Play" }).on_hover_text("Space").clicked() {
                self.rig_toggle_play();
            }
            ui.label(RichText::new("Frame").color(MUTED));
            let mut frame = self.rig.frame;
            if ui.add(egui::DragValue::new(&mut frame).range(0..=self.objects[active].rig.clips[clip_index].length)).changed() {
                self.rig_set_frame(frame);
            }
            ui.checkbox(&mut self.rig.auto_key, "Auto-key").on_hover_text("On: every change to a pose is written as a key at the current frame.\nOff: nothing is kept until you press Key, and moving to another frame discards unkeyed changes.");
        });
        if !has_clip || self.objects[active].rig.clips.is_empty() {
            return;
        }
        let clip_index = self.rig.clip.min(self.objects[active].rig.clips.len() - 1);
        let bone = self.rig.bone;
        let key_here = bone.and_then(|b| self.objects[active].rig.clips[clip_index].key_at(b, self.rig.frame).map(|k| k.ease));
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            if ui.add_enabled(bone.is_some(), egui::Button::new("Key").small()).on_hover_text("Key the selected bone's pose at this frame  ·  I").clicked() {
                self.rig_key(false);
            }
            if ui.small_button("Key all").on_hover_text("Key every bone at this frame  ·  Shift+I").clicked() {
                self.rig_key(true);
            }
            if ui.add_enabled(key_here.is_some(), egui::Button::new("Delete key").small()).on_hover_text("Remove the selected bone's key at this frame  ·  Alt+I (Alt+Shift+I: every bone's)").clicked() {
                self.rig_delete_key(false);
            }
            ui.label(RichText::new("Ease").color(MUTED));
            ui.add_enabled_ui(key_here.is_some(), |ui| {
                let mut ease = key_here.unwrap_or_default();
                let label = |e: Ease| match e {
                    Ease::Linear => "Linear",
                    Ease::Smooth => "Smooth",
                    Ease::Step => "Stepped",
                };
                egui::ComboBox::from_id_salt("rig-ease").selected_text(label(ease)).width(70.0).show_ui(ui, |ui| {
                    for e in [Ease::Linear, Ease::Smooth, Ease::Step] {
                        ui.selectable_value(&mut ease, e, label(e));
                    }
                }).response.on_hover_text("How the selected bone travels from this key to the next.\nLinear: steadily. Smooth: eases out and in. Stepped: holds, then jumps (the pixel-art look).\nNew keys take the easing of the key before them.").on_disabled_hover_text("Go to a frame where the selected bone has a key");
                if key_here.is_some_and(|k| k != ease) {
                    if let Some(b) = bone {
                        self.push_undo();
                        let frame = self.rig.frame;
                        let clip = &mut self.objects[active].rig.clips[clip_index];
                        let pose = clip.key_at(b, frame).map(|k| k.pose).unwrap_or_default();
                        clip.set_key(b, frame, pose, Some(ease));
                    }
                }
            });
            if ui.small_button("All stepped").on_hover_text("Make every key in this clip stepped").clicked() {
                self.push_undo();
                for key in self.objects[active].rig.clips[clip_index].tracks.iter_mut().flatten() {
                    key.ease = Ease::Step;
                }
            }
            ui.separator();
            if ui.small_button("Copy pose").clicked() {
                self.rig_copy_pose();
            }
            if ui.add_enabled(!self.rig.clipboard.is_empty(), egui::Button::new("Paste").small()).clicked() {
                self.rig_paste_pose(false);
            }
            if ui.add_enabled(!self.rig.clipboard.is_empty(), egui::Button::new("Paste mirrored").small())
                .on_hover_text("Paste the pose flipped left to right: what the left arm did, the right arm does. Bones are paired by name (.L / .R, _L / _R, Left / Right); the mirror plane is X = 0.")
                .clicked()
            {
                self.rig_paste_pose(true);
            }
            if ui.small_button("Reset pose").on_hover_text("Every bone back to rest at this frame").clicked() {
                self.rig_reset_pose(false);
            }
        });

        // ---- the strip: frames along the bottom, a diamond for every key
        let clip = &self.objects[active].rig.clips[clip_index];
        let length = clip.length.max(1);
        let (strip, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), Sense::click_and_drag());
        let painter = ui.painter().with_clip_rect(strip);
        painter.rect_filled(strip, 4.0, Color32::from_rgb(30, 32, 36));
        let (left, right) = (strip.left() + 14.0, strip.right() - 14.0);
        let x_of = |frame: f32| left + (right - left) * frame / length as f32;
        let every = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000].into_iter().find(|&n| (right - left) / length as f32 * n as f32 >= 34.0).unwrap_or(1000);
        for f in 0..=length {
            let x = x_of(f as f32);
            let major = f % every == 0;
            if major || (right - left) / length as f32 >= 5.0 {
                painter.line_segment([egui::pos2(x, strip.bottom() - if major { 12.0 } else { 5.0 }), egui::pos2(x, strip.bottom() - 1.0)], Stroke::new(1.0, Color32::from_gray(if major { 110 } else { 70 })));
            }
            if major {
                painter.text(egui::pos2(x + 3.0, strip.bottom() - 13.0), egui::Align2::LEFT_BOTTOM, f.to_string(), egui::FontId::proportional(9.5), Color32::from_gray(140));
            }
        }
        let diamond = |x: f32, y: f32, r: f32, colour: Color32| {
            painter.add(egui::Shape::convex_polygon(vec![egui::pos2(x, y - r), egui::pos2(x + r, y), egui::pos2(x, y + r), egui::pos2(x - r, y)], colour, Stroke::new(1.0, Color32::BLACK)));
        };
        for frame in clip.key_frames() {
            diamond(x_of(frame as f32), strip.top() + 8.0, 3.0, Color32::from_gray(150));
        }
        if let Some(keys) = bone.and_then(|b| clip.tracks.get(b)) {
            for key in keys {
                diamond(x_of(key.frame as f32), strip.top() + 8.0, 4.5, ACCENT);
            }
        }
        let now = if self.rig.playing { self.rig.play_pos as f32 } else { self.rig.frame as f32 };
        painter.line_segment([egui::pos2(x_of(now), strip.top()), egui::pos2(x_of(now), strip.bottom())], Stroke::new(2.0, Color32::from_rgb(110, 190, 255)));
        let frame_at = |p: Pos2| (((p.x - left) / (right - left) * length as f32).round() as i32).clamp(0, length);
        // The key under a point of the strip, if it is on the row of diamonds.
        let keyed = clip.key_frames();
        let key_under = |p: Pos2| keyed.iter().copied().filter(|_| p.y <= strip.top() + 17.0).map(|f| (f, (x_of(f as f32) - p.x).abs())).filter(|k| k.1 <= 8.0).min_by(|a, b| a.1.total_cmp(&b.1)).map(|k| k.0);
        let pointer = resp.interact_pointer_pos();
        let hover_key = resp.hover_pos().and_then(key_under);
        if hover_key.is_some() && self.rig.key_drag.is_none() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
        let shift = ui.input(|i| i.modifiers.shift);
        if resp.drag_started_by(PointerButton::Primary) {
            let press = ui.input(|i| i.pointer.press_origin());
            if let Some(from) = press.and_then(key_under) {
                // Drag a diamond to retime its keys (with Shift: only the selected bone's key).
                let before = clip.clone();
                self.push_undo();
                self.rig.key_drag = Some((from, before, bone.filter(|_| shift)));
            }
        }
        if let Some((from, before, only)) = self.rig.key_drag.take() {
            if let Some(p) = pointer.filter(|_| resp.dragged_by(PointerButton::Primary)) {
                let to = frame_at(p);
                // Always moved from the clip as it was, so passing over another key does not eat it.
                let mut moved = before.clone();
                moved.move_keys(from, to, only);
                self.objects[active].rig.clips[clip_index] = moved;
                self.rig.frame = to;
                self.rig.playing = false;
                self.rig_apply_frame();
                self.status = format!("Key moved from frame {from} to {to}.");
                self.rig.key_drag = Some((from, before, only));
            } else if self.objects[active].rig.clips[clip_index] == before {
                self.revert_last();
            }
        } else if resp.clicked_by(PointerButton::Secondary) {
            // Right-click a diamond: remove the keys on that frame.
            if let Some(frame) = pointer.and_then(key_under) {
                self.push_undo();
                let clip = &mut self.objects[active].rig.clips[clip_index];
                for b in 0..clip.tracks.len() {
                    clip.remove_key(b, frame);
                }
                self.rig_apply_frame();
                self.status = format!("Keys on frame {frame} removed.");
            }
        } else if let Some(p) = pointer.filter(|_| resp.dragged_by(PointerButton::Primary) || resp.clicked_by(PointerButton::Primary)) {
            let frame = frame_at(p);
            if frame != self.rig.frame || self.rig.playing {
                self.rig_set_frame(frame);
            }
        }
        resp.on_hover_text("Click or drag to move through the clip. Drag a diamond to retime its keys (Shift: only the selected bone's). Right-click a diamond to remove its keys.");
        ui.add_space(3.0);
    }
}
