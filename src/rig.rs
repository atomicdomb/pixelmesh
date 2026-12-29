//! Skeletons, skin weights and keyframe animation.
//!
//! A rig belongs to one object. Bones are stored in their rest position as a head and a
//! tail point in the same space as the mesh. A pose is stored in world-aligned axes about
//! the bone's head, which keeps the maths and the FBX export simple and means bones can be
//! moved after animating without disturbing the keys. The editor still offers each bone's
//! own axes (along the bone, and across it) for turning and moving: see `Rig::bone_axes`.

use crate::mesh::Mesh;
use glam::{Affine3A, Quat, Vec3};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bone {
    pub name: String,
    pub parent: Option<usize>,
    /// The joint the bone turns about.
    pub head: Vec3,
    /// The far end. Only used for display and for automatic weights.
    pub tail: Vec3,
}

/// How a bone differs from its rest position, relative to its parent.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pose {
    pub pos: Vec3,
    pub rot: Quat,
    pub scale: Vec3,
}

impl Pose {
    pub const REST: Pose = Pose { pos: Vec3::ZERO, rot: Quat::IDENTITY, scale: Vec3::ONE };

    pub fn is_rest(&self) -> bool {
        self.pos.abs_diff_eq(Vec3::ZERO, 1e-6) && self.rot.dot(Quat::IDENTITY).abs() > 1.0 - 1e-6 && self.scale.abs_diff_eq(Vec3::ONE, 1e-6)
    }

    fn mix(&self, other: &Pose, t: f32) -> Pose {
        Pose { pos: self.pos.lerp(other.pos, t), rot: self.rot.slerp(other.rot, t), scale: self.scale.lerp(other.scale, t) }
    }

    /// The same pose seen in a mirror whose face points along `normal`.
    pub fn mirrored(&self, normal: Vec3) -> Pose {
        let n = normal.normalize_or(Vec3::X);
        // A reflection flips a turn's direction: its axis is reflected and then reversed.
        let v = Vec3::new(self.rot.x, self.rot.y, self.rot.z);
        let v = 2.0 * v.dot(n) * n - v;
        // Scale is per axis; a mirror facing a main axis leaves it as it is.
        Pose { pos: self.pos - 2.0 * self.pos.dot(n) * n, rot: Quat::from_xyzw(v.x, v.y, v.z, self.rot.w), scale: self.scale }
    }

    /// The same pose after the whole object was turned by `turn` and resized by `scale`.
    fn carried(&self, turn: Quat, scale: Vec3) -> Pose {
        Pose { pos: turn * (self.pos * scale), rot: (turn * self.rot * turn.inverse()).normalize(), scale: self.scale }
    }
}

impl Default for Pose {
    fn default() -> Self {
        Pose::REST
    }
}

/// How the pose travels from one key to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Ease {
    /// At a steady rate.
    #[default]
    Linear,
    /// Slowly out of this key and slowly into the next.
    Smooth,
    /// Holds this key, then jumps: the usual choice for pixel-art animation.
    Step,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Key {
    pub frame: i32,
    pub pose: Pose,
    /// How to get from this key to the next one.
    #[serde(default)]
    pub ease: Ease,
}

/// One animation: idle, walk, attack...
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub name: String,
    /// Last frame; the clip runs from frame 0 to this one.
    pub length: i32,
    pub fps: f32,
    /// Keys for each bone, in frame order. Same length as the rig's bone list.
    pub tracks: Vec<Vec<Key>>,
}

impl Clip {
    pub fn new(name: impl Into<String>, bones: usize) -> Self {
        Clip { name: name.into(), length: 24, fps: 12.0, tracks: vec![Vec::new(); bones] }
    }

    /// The pose of one bone at a (possibly fractional) frame.
    pub fn sample(&self, bone: usize, frame: f32) -> Pose {
        let Some(keys) = self.tracks.get(bone).filter(|k| !k.is_empty()) else { return Pose::REST };
        let next = keys.partition_point(|k| k.frame as f32 <= frame);
        if next == 0 {
            return keys[0].pose;
        }
        let a = &keys[next - 1];
        let Some(b) = keys.get(next) else { return a.pose };
        let t = (frame - a.frame as f32) / (b.frame - a.frame).max(1) as f32;
        let t = match a.ease {
            Ease::Linear => t,
            Ease::Smooth => t * t * (3.0 - 2.0 * t),
            Ease::Step => 0.0,
        };
        a.pose.mix(&b.pose, t)
    }

    /// Every bone's pose at a frame.
    pub fn pose_at(&self, frame: f32) -> Vec<Pose> {
        (0..self.tracks.len()).map(|b| self.sample(b, frame)).collect()
    }

    pub fn key_at(&self, bone: usize, frame: i32) -> Option<&Key> {
        self.tracks.get(bone)?.iter().find(|k| k.frame == frame)
    }

    /// Set (or replace) a key. A replaced key keeps its easing unless one is given.
    pub fn set_key(&mut self, bone: usize, frame: i32, pose: Pose, ease: Option<Ease>) {
        let Some(keys) = self.tracks.get_mut(bone) else { return };
        match keys.binary_search_by_key(&frame, |k| k.frame) {
            Ok(i) => {
                keys[i].pose = pose;
                if let Some(e) = ease {
                    keys[i].ease = e;
                }
            }
            Err(i) => {
                // A new key eases like the one before it, so a stepped animation stays stepped.
                let ease = ease.or(i.checked_sub(1).map(|p| keys[p].ease)).unwrap_or_default();
                keys.insert(i, Key { frame, pose, ease });
            }
        }
    }

    pub fn remove_key(&mut self, bone: usize, frame: i32) -> bool {
        let Some(keys) = self.tracks.get_mut(bone) else { return false };
        let before = keys.len();
        keys.retain(|k| k.frame != frame);
        keys.len() != before
    }

    /// Move the keys at one frame to another (every bone's, or one bone's). Keys already at
    /// the target frame are replaced. Returns how many keys moved.
    pub fn move_keys(&mut self, from: i32, to: i32, bone: Option<usize>) -> usize {
        if from == to {
            return 0;
        }
        let mut moved = 0;
        for (b, keys) in self.tracks.iter_mut().enumerate() {
            if bone.is_some_and(|only| only != b) {
                continue;
            }
            let Some(at) = keys.iter().position(|k| k.frame == from) else { continue };
            let mut key = keys.remove(at);
            key.frame = to;
            keys.retain(|k| k.frame != to);
            let slot = keys.partition_point(|k| k.frame < to);
            keys.insert(slot, key);
            moved += 1;
        }
        moved
    }

    /// Frames that have a key on any bone, in order.
    pub fn key_frames(&self) -> Vec<i32> {
        let mut frames: Vec<i32> = self.tracks.iter().flatten().map(|k| k.frame).collect();
        frames.sort_unstable();
        frames.dedup();
        frames
    }
}

/// Weights of one vertex: (bone, weight) pairs that add up to 1. Empty = not skinned.
pub type Influences = Vec<(u32, f32)>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rig {
    #[serde(default)]
    pub bones: Vec<Bone>,
    /// One entry per mesh vertex.
    #[serde(default)]
    pub weights: Vec<Influences>,
    #[serde(default)]
    pub clips: Vec<Clip>,
}

/// The other side's name for a bone: "Arm.L" <-> "Arm.R", "LeftArm" <-> "RightArm", and so on.
pub fn mirror_name(name: &str) -> Option<String> {
    const ENDS: [(&str, &str); 6] = [(".L", ".R"), ("_L", "_R"), (".l", ".r"), ("_l", "_r"), (" L", " R"), ("-L", "-R")];
    for (a, b) in ENDS {
        for (from, to) in [(a, b), (b, a)] {
            if let Some(stem) = name.strip_suffix(from) {
                return Some(format!("{stem}{to}"));
            }
        }
    }
    const WORDS: [(&str, &str); 2] = [("Left", "Right"), ("left", "right")];
    for (a, b) in WORDS {
        for (from, to) in [(a, b), (b, a)] {
            if name.contains(from) {
                return Some(name.replacen(from, to, 1));
            }
        }
    }
    None
}

/// A mirror: the plane through `point` facing along `normal`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mirror {
    pub point: Vec3,
    pub normal: Vec3,
}

impl Mirror {
    pub fn new(point: Vec3, normal: Vec3) -> Self {
        Mirror { point, normal: normal.normalize_or(Vec3::X) }
    }

    /// How far a point is in front of the mirror (negative: behind it).
    pub fn side(&self, p: Vec3) -> f32 {
        (p - self.point).dot(self.normal)
    }

    pub fn reflect(&self, p: Vec3) -> Vec3 {
        p - 2.0 * self.side(p) * self.normal
    }
}

fn quantise(p: Vec3) -> (i64, i64, i64) {
    ((p.x * 4096.0).round() as i64, (p.y * 4096.0).round() as i64, (p.z * 4096.0).round() as i64)
}

/// For every vertex, the vertex at its mirror image (itself for one on the mirror), if any.
pub fn mirror_vertices(positions: &[Vec3], mirror: &Mirror) -> Vec<Option<usize>> {
    let at: std::collections::HashMap<_, usize> = positions.iter().enumerate().map(|(i, &p)| (quantise(p), i)).collect();
    positions.iter().enumerate().map(|(i, &p)| {
        if mirror.side(p).abs() < 1e-4 {
            return Some(i);
        }
        let image = mirror.reflect(p);
        at.get(&quantise(image)).copied().or_else(|| {
            // Not exactly there: accept the nearest vertex if it is very close.
            let (j, d) = positions.iter().enumerate().map(|(j, q)| (j, q.distance_squared(image))).min_by(|a, b| a.1.total_cmp(&b.1))?;
            (d < 1e-4).then_some(j)
        })
    }).collect()
}

/// The mesh's vertex positions bent by a set of skin matrices. Vertices without weights stay put.
pub fn skin_points(positions: &[Vec3], weights: &[Influences], skin: &[Affine3A]) -> Vec<Vec3> {
    positions.iter().enumerate().map(|(v, &p)| {
        let Some(influences) = weights.get(v).filter(|w| !w.is_empty()) else { return p };
        let mut out = Vec3::ZERO;
        let mut total = 0.0;
        for &(bone, weight) in influences {
            if let Some(m) = skin.get(bone as usize) {
                out += m.transform_point3(p) * weight;
                total += weight;
            }
        }
        if total > 1e-6 { out / total } else { p }
    }).collect()
}

/// The move, turn and resize that carries every `old` point onto its `new` one, if there is
/// one: used to notice that a whole object was transformed, so its skeleton can follow.
pub fn fit_transform(old: &[Vec3], new: &[Vec3]) -> Option<Affine3A> {
    if old.len() != new.len() || old.is_empty() {
        return None;
    }
    let size = old.iter().fold(0f32, |m, p| m.max(p.distance(old[0]))).max(1e-3);
    let far = |score: &dyn Fn(Vec3) -> f32| (0..old.len()).map(|i| (i, score(old[i]))).max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
    let a = 0;
    let (b, spread) = far(&|p| p.distance(old[a]));
    let fits = |m: &Affine3A| old.iter().zip(new).all(|(o, n)| m.transform_point3(*o).distance(*n) < size * 2e-3 + 1e-4);
    let shift = Affine3A::from_translation(new[a] - old[a]);
    if spread < size * 1e-3 {
        return fits(&shift).then_some(shift);
    }
    let along = (old[b] - old[a]).normalize();
    let (c, off_line) = far(&|p| (p - old[a]).cross(along).length());
    if off_line < size * 1e-3 {
        return fits(&shift).then_some(shift);
    }
    let normal = (old[b] - old[a]).cross(old[c] - old[a]);
    let (d, off_plane) = far(&|p| (p - old[a]).dot(normal.normalize()).abs());
    // A flat mesh has no fourth corner to measure from: stand one on the face instead.
    let stand = |points: &[Vec3]| {
        let n = (points[b] - points[a]).cross(points[c] - points[a]);
        n.normalize_or_zero() * n.length().sqrt()
    };
    let (old_d, new_d) = if off_plane < size * 1e-3 { (stand(old), stand(new)) } else { (old[d] - old[a], new[d] - new[a]) };
    let from = glam::Mat3::from_cols(old[b] - old[a], old[c] - old[a], old_d);
    let to = glam::Mat3::from_cols(new[b] - new[a], new[c] - new[a], new_d);
    if from.determinant().abs() < 1e-12 {
        return None;
    }
    let linear = to * from.inverse();
    let m = Affine3A::from_mat3_translation(linear, new[a] - linear * old[a]);
    fits(&m).then_some(m)
}

fn point_segment_distance(p: Vec3, a: Vec3, b: Vec3) -> f32 {
    let ab = b - a;
    let t = if ab.length_squared() < 1e-12 { 0.0 } else { ((p - a).dot(ab) / ab.length_squared()).clamp(0.0, 1.0) };
    p.distance(a + ab * t)
}

impl Rig {
    pub fn is_empty(&self) -> bool {
        self.bones.is_empty()
    }

    /// Bones listed so that every parent comes before its children.
    fn order(&self) -> Vec<usize> {
        let mut order = Vec::with_capacity(self.bones.len());
        let mut done = vec![false; self.bones.len()];
        // Parents can sit anywhere in the list; a few passes sort them out. A cycle (which the
        // editor never makes) just leaves its bones for last.
        for _ in 0..self.bones.len().max(1) {
            for (i, b) in self.bones.iter().enumerate() {
                if !done[i] && b.parent.is_none_or(|p| p >= self.bones.len() || done[p]) {
                    done[i] = true;
                    order.push(i);
                }
            }
        }
        order.extend((0..self.bones.len()).filter(|&i| !done[i]));
        order
    }

    fn parent_of(&self, bone: usize) -> Option<usize> {
        self.bones[bone].parent.filter(|&p| p < self.bones.len() && p != bone)
    }

    /// Where each bone's own frame sits in the world for a pose (missing poses count as rest).
    pub fn world_matrices(&self, poses: &[Pose]) -> Vec<Affine3A> {
        let mut world = vec![Affine3A::IDENTITY; self.bones.len()];
        for i in self.order() {
            let pose = poses.get(i).copied().unwrap_or_default();
            let own = Affine3A::from_scale_rotation_translation(pose.scale, pose.rot, pose.pos);
            world[i] = match self.parent_of(i) {
                Some(p) => world[p] * Affine3A::from_translation(self.bones[i].head - self.bones[p].head) * own,
                None => Affine3A::from_translation(self.bones[i].head) * own,
            };
        }
        world
    }

    /// For each bone, the transform that carries a rest-pose point bound to it into the pose.
    pub fn skin_matrices(&self, poses: &[Pose]) -> Vec<Affine3A> {
        self.world_matrices(poses).into_iter().zip(&self.bones).map(|(w, b)| w * Affine3A::from_translation(-b.head)).collect()
    }

    /// Each bone's head and tail in a pose.
    pub fn posed_bones(&self, poses: &[Pose]) -> Vec<(Vec3, Vec3)> {
        self.skin_matrices(poses).iter().zip(&self.bones).map(|(m, b)| (m.transform_point3(b.head), m.transform_point3(b.tail))).collect()
    }

    /// The combined turn of a bone's parents in a pose (identity for a root bone).
    pub fn parent_rotation(&self, bone: usize, poses: &[Pose]) -> Quat {
        let mut chain = Vec::new();
        let mut at = self.parent_of(bone);
        while let Some(p) = at {
            if chain.contains(&p) {
                break;
            }
            chain.push(p);
            at = self.parent_of(p);
        }
        chain.iter().rev().fold(Quat::IDENTITY, |q, &p| q * poses.get(p).map_or(Quat::IDENTITY, |pose| pose.rot))
    }

    /// The mesh's vertex positions bent into a pose. Vertices without weights stay put.
    pub fn skinned(&self, mesh: &Mesh, poses: &[Pose]) -> Vec<Vec3> {
        skin_points(&mesh.positions, &self.weights, &self.skin_matrices(poses))
    }

    /// A bone's own axes at rest: Y runs along the bone from head to tail, X and Z across it.
    /// A bone pointing straight up has the object's axes.
    pub fn bone_axes(&self, bone: usize) -> [Vec3; 3] {
        let Some(b) = self.bones.get(bone) else { return [Vec3::X, Vec3::Y, Vec3::Z] };
        let y = (b.tail - b.head).normalize_or(Vec3::Y);
        let across = if y.dot(Vec3::Z).abs() > 0.999 { Vec3::X * -y.dot(Vec3::Z).signum() } else { Vec3::Z };
        let x = y.cross(across).normalize_or(Vec3::X);
        [x, y, x.cross(y)]
    }

    /// The bone whose shaft passes nearest to a point.
    pub fn nearest_bone(&self, p: Vec3) -> Option<usize> {
        (0..self.bones.len()).min_by(|&a, &b| {
            let d = |i: usize| point_segment_distance(p, self.bones[i].head, self.bones[i].tail);
            d(a).total_cmp(&d(b))
        })
    }

    /// Bones in the order a tree view lists them, each with how deep it sits.
    pub fn tree(&self) -> Vec<(usize, usize)> {
        let mut depth = vec![0usize; self.bones.len()];
        let order = self.order();
        for &i in &order {
            depth[i] = self.parent_of(i).map_or(0, |p| depth[p] + 1);
        }
        let mut out = Vec::with_capacity(order.len());
        fn visit(rig: &Rig, bone: usize, depth: &[usize], out: &mut Vec<(usize, usize)>) {
            if out.len() > rig.bones.len() {
                return;
            }
            out.push((bone, depth[bone]));
            for child in 0..rig.bones.len() {
                if rig.parent_of(child) == Some(bone) {
                    visit(rig, child, depth, out);
                }
            }
        }
        for root in (0..self.bones.len()).filter(|&i| self.parent_of(i).is_none()) {
            visit(self, root, &depth, &mut out);
        }
        out
    }

    /// How many vertices each bone has any hold on.
    pub fn vertex_counts(&self) -> Vec<usize> {
        let mut counts = vec![0; self.bones.len()];
        for w in self.weights.iter().flatten() {
            if let Some(c) = counts.get_mut(w.0 as usize) {
                *c += 1;
            }
        }
        counts
    }

    /// The bone with the strongest hold on a vertex.
    pub fn main_bone(&self, vertex: usize) -> Option<usize> {
        self.weights.get(vertex)?.iter().max_by(|a, b| a.1.total_cmp(&b.1)).map(|w| w.0 as usize)
    }

    /// The bone on the other side with the matching name ("Arm.L" for "Arm.R").
    pub fn partner(&self, bone: usize) -> Option<usize> {
        let name = mirror_name(&self.bones.get(bone)?.name)?;
        self.bones.iter().position(|b| b.name == name)
    }

    /// Carry the skeleton along when the whole object is moved, turned or resized:
    /// `place` says where a point goes, `turn` and `scale` are the turn and resize in it.
    pub fn transform(&mut self, place: impl Fn(Vec3) -> Vec3, turn: Quat, scale: Vec3) {
        for b in &mut self.bones {
            (b.head, b.tail) = (place(b.head), place(b.tail));
        }
        if turn.dot(Quat::IDENTITY).abs() > 1.0 - 1e-7 && scale.abs_diff_eq(Vec3::ONE, 1e-6) {
            return;
        }
        for key in self.clips.iter_mut().flat_map(|c| c.tracks.iter_mut()).flatten() {
            key.pose = key.pose.carried(turn, scale);
        }
    }

    /// Bones that sit to one side of the mirror but are not named for a side, with the side
    /// each is on (true = the side the mirror faces). `slack` is how near the mirror still
    /// counts as the middle.
    pub fn unsided(&self, mirror: &Mirror, slack: f32) -> Vec<(usize, bool)> {
        self.bones.iter().enumerate().filter(|(_, b)| mirror_name(&b.name).is_none()).filter_map(|(i, b)| {
            let middle = mirror.side((b.head + b.tail) * 0.5);
            (middle.abs() > slack).then_some((i, middle > 0.0))
        }).collect()
    }

    /// Name every such bone for its side: ".L" on the side the mirror faces (+X, the
    /// character's left when it looks along +Z), ".R" on the other. Returns how many were renamed.
    pub fn name_sides(&mut self, mirror: &Mirror, slack: f32) -> usize {
        let sided = self.unsided(mirror, slack);
        for &(i, positive) in &sided {
            let name = format!("{}{}", self.bones[i].name, if positive { ".L" } else { ".R" });
            self.bones[i].name = self.unique_name(&name);
        }
        sided.len()
    }

    /// Make the skeleton symmetric: every bone with a side in its name (".L", "_R", "Left"...)
    /// gets a mirrored partner on the other side, parented to the partner of its parent.
    /// `from` picks the side to copy when both exist (that bone's side wins); without it only
    /// missing partners are made. Returns (bones created, bones moved).
    pub fn symmetrize(&mut self, mirror: &Mirror, from: Option<usize>) -> (usize, usize) {
        // Which side is the source: positive or negative side of the mirror.
        let side_of = |b: &Bone| mirror.side((b.head + b.tail) * 0.5) >= 0.0;
        let source_side = from.and_then(|i| self.bones.get(i)).filter(|b| mirror_name(&b.name).is_some()).map(side_of);
        let (mut created, mut moved) = (0, 0);
        for i in self.order() {
            let Some(other_name) = mirror_name(&self.bones[i].name) else { continue };
            let (head, tail) = (mirror.reflect(self.bones[i].head), mirror.reflect(self.bones[i].tail));
            match self.bones.iter().position(|b| b.name == other_name) {
                Some(j) => {
                    if source_side == Some(side_of(&self.bones[i])) && (self.bones[j].head.distance(head) > 1e-5 || self.bones[j].tail.distance(tail) > 1e-5) {
                        (self.bones[j].head, self.bones[j].tail) = (head, tail);
                        moved += 1;
                    }
                }
                None => {
                    let parent = self.parent_of(i).map(|p| self.partner(p).unwrap_or(p));
                    self.add_bone(other_name, parent, head, tail);
                    created += 1;
                }
            }
        }
        (created, moved)
    }

    // ------------------------------------------------------------ bones

    pub fn add_bone(&mut self, name: impl Into<String>, parent: Option<usize>, head: Vec3, tail: Vec3) -> usize {
        self.bones.push(Bone { name: name.into(), parent, head, tail });
        for clip in &mut self.clips {
            clip.tracks.push(Vec::new());
        }
        self.bones.len() - 1
    }

    /// A name no other bone has, starting from `base`.
    pub fn unique_name(&self, base: &str) -> String {
        if !self.bones.iter().any(|b| b.name == base) {
            return base.to_string();
        }
        (2..).map(|n| format!("{base}{n}")).find(|name| !self.bones.iter().any(|b| b.name == *name)).unwrap()
    }

    /// Remove a bone. Its children move up to its parent, and vertices it held are shared
    /// out among their other bones (or handed to the parent if it was their only one).
    pub fn remove_bone(&mut self, bone: usize) {
        if bone >= self.bones.len() {
            return;
        }
        let parent = self.parent_of(bone);
        let remap = |i: usize| if i > bone { i - 1 } else { i };
        self.bones.remove(bone);
        for b in &mut self.bones {
            b.parent = match b.parent {
                Some(p) if p == bone => parent.map(remap),
                Some(p) => Some(remap(p)),
                None => None,
            };
        }
        for influences in &mut self.weights {
            let had = influences.iter().any(|w| w.0 as usize == bone);
            influences.retain(|w| w.0 as usize != bone);
            for w in influences.iter_mut() {
                w.0 = remap(w.0 as usize) as u32;
            }
            if had && influences.is_empty() {
                if let Some(p) = parent {
                    influences.push((remap(p) as u32, 1.0));
                }
            }
            normalize(influences);
        }
        for clip in &mut self.clips {
            if bone < clip.tracks.len() {
                clip.tracks.remove(bone);
            }
        }
    }

    /// True if making `parent` the parent of `bone` would form a loop.
    pub fn would_loop(&self, bone: usize, parent: usize) -> bool {
        let mut at = Some(parent);
        let mut steps = 0;
        while let Some(p) = at {
            if p == bone || steps > self.bones.len() {
                return true;
            }
            at = self.parent_of(p);
            steps += 1;
        }
        false
    }

    // ---------------------------------------------------------- weights

    /// Give every vertex weights from the bones nearest to it. `influences` = 1 binds each
    /// vertex to its single nearest bone (parts move rigidly: crisp, and usually right for
    /// blocky models); 2 blends the two nearest, which bends more softly at joints.
    ///
    /// Two things keep a bone from grabbing what merely happens to be near it. A separate
    /// piece of the mesh (an arm built as its own box) only looks at the bones that run
    /// inside it, when there are any. And a bone has little pull on vertices that lie behind
    /// its joint, on its parent's side.
    pub fn auto_weights(&mut self, mesh: &Mesh, influences: usize) {
        // Pieces of the mesh: vertices joined through faces.
        let mut piece: Vec<usize> = (0..mesh.positions.len()).collect();
        fn root(piece: &mut [usize], mut v: usize) -> usize {
            while piece[v] != v {
                piece[v] = piece[piece[v]];
                v = piece[v];
            }
            v
        }
        for face in &mesh.faces {
            let first = root(&mut piece, face.verts[0] as usize);
            for &v in &face.verts[1..] {
                let r = root(&mut piece, v as usize);
                piece[r] = first;
            }
        }
        let mut boxes: std::collections::HashMap<usize, (Vec3, Vec3)> = std::collections::HashMap::new();
        for v in 0..mesh.positions.len() {
            let p = mesh.positions[v];
            let r = root(&mut piece, v);
            boxes.entry(r).and_modify(|b| *b = (b.0.min(p), b.1.max(p))).or_insert((p, p));
        }
        // The bones that run inside each piece: those whose middle is within its bounds.
        let inside: std::collections::HashMap<usize, Vec<usize>> = boxes.iter().map(|(&r, &(lo, hi))| {
            let slack = (hi - lo).max_element() * 0.05 + 1e-4;
            let bones = (0..self.bones.len()).filter(|&i| {
                let mid = (self.bones[i].head + self.bones[i].tail) * 0.5;
                mid.cmpge(lo - slack).all() && mid.cmple(hi + slack).all()
            }).collect();
            (r, bones)
        }).collect();
        let all: Vec<usize> = (0..self.bones.len()).collect();
        self.weights = (0..mesh.positions.len()).map(|v| {
            let own = &inside[&root(&mut piece, v)];
            self.nearest_bones(mesh.positions[v], influences, if own.is_empty() { &all } else { own })
        }).collect();
    }

    fn nearest_bones(&self, p: Vec3, influences: usize, among: &[usize]) -> Influences {
        let mut near: Vec<(u32, f32)> = among.iter().map(|&i| {
            let b = &self.bones[i];
            let behind = self.parent_of(i).is_some() && (p - b.head).dot(b.tail - b.head) < 0.0;
            (i as u32, point_segment_distance(p, b.head, b.tail) * if behind { 3.0 } else { 1.0 })
        }).collect();
        near.sort_by(|a, b| a.1.total_cmp(&b.1));
        near.truncate(influences.clamp(1, 4));
        let Some(&(_, closest)) = near.first() else { return Vec::new() };
        // Weight falls off quickly with distance, so a bone clearly nearer wins outright.
        let mut out: Influences = near.iter().map(|&(i, d)| (i, ((closest + 1e-4) / (d + 1e-4)).powi(4))).filter(|w| w.1 > 0.05).collect();
        normalize(&mut out);
        out
    }

    /// Set the weight of one bone on some vertices; their other bones share what is left.
    pub fn set_weight(&mut self, verts: impl IntoIterator<Item = u32>, bone: usize, weight: f32, vertex_count: usize) {
        self.weights.resize(vertex_count, Vec::new());
        let weight = weight.clamp(0.0, 1.0);
        for v in verts {
            let Some(influences) = self.weights.get_mut(v as usize) else { continue };
            influences.retain(|w| w.0 as usize != bone);
            let rest: f32 = influences.iter().map(|w| w.1).sum();
            if rest > 1e-6 {
                for w in influences.iter_mut() {
                    w.1 *= (1.0 - weight) / rest;
                }
            }
            if weight > 0.0 {
                influences.push((bone as u32, weight));
            }
            influences.retain(|w| w.1 > 1e-4);
            // At most four bones per vertex: what game engines expect.
            influences.sort_by(|a, b| b.1.total_cmp(&a.1));
            influences.truncate(4);
            normalize(influences);
        }
    }

    /// Nudge one bone's weight on a vertex up or down.
    pub fn add_weight(&mut self, vertex: u32, bone: usize, amount: f32, vertex_count: usize) {
        let now = self.weight_of(vertex as usize, bone);
        let target = (now + amount).clamp(0.0, 1.0);
        if (target - now).abs() > 1e-5 {
            self.set_weight([vertex], bone, target, vertex_count);
        }
    }

    /// The same influences with every bone swapped for its partner on the other side.
    pub fn swap_sides(&self, influences: &Influences) -> Influences {
        let mut out: Influences = Vec::with_capacity(influences.len());
        for &(bone, weight) in influences {
            let bone = self.partner(bone as usize).unwrap_or(bone as usize) as u32;
            match out.iter_mut().find(|w| w.0 == bone) {
                Some(w) => w.1 += weight,
                None => out.push((bone, weight)),
            }
        }
        out
    }

    /// Copy the weights of one half of the mesh onto the other, swapping left and right bones.
    /// `positive` = copy from the side the mirror faces. Returns how many vertices on the
    /// receiving side had no mirror image to copy from.
    pub fn mirror_weights(&mut self, positions: &[Vec3], mirror: &Mirror, positive: bool) -> usize {
        self.weights.resize(positions.len(), Vec::new());
        let images = mirror_vertices(positions, mirror);
        let mut missing = 0;
        for (v, &p) in positions.iter().enumerate() {
            let side = mirror.side(p);
            if side.abs() < 1e-4 || (side > 0.0) == positive {
                continue;
            }
            match images[v] {
                Some(source) => self.weights[v] = self.swap_sides(&self.weights[source].clone()),
                None => missing += 1,
            }
        }
        missing
    }

    pub fn weight_of(&self, vertex: usize, bone: usize) -> f32 {
        self.weights.get(vertex).and_then(|w| w.iter().find(|w| w.0 as usize == bone)).map_or(0.0, |w| w.1)
    }

    /// How many vertices have no weights at all.
    pub fn unweighted(&self, vertex_count: usize) -> usize {
        (0..vertex_count).filter(|&v| self.weights.get(v).is_none_or(|w| w.is_empty())).count()
    }

    /// The mesh's vertices were renumbered (faces deleted, extruded, cut, merged...). Carry
    /// the weights over. A vertex still in its old place keeps its weights. A new vertex takes
    /// a blend of the old vertices nearest to it, so a vertex cut into the middle of an edge
    /// ends up half way between the weights of the edge's two ends.
    pub fn remap_weights(&mut self, old: &[Vec3], new: &[Vec3]) {
        if self.weights.is_empty() || old.is_empty() {
            self.weights.resize(new.len(), Vec::new());
            return;
        }
        let exact: std::collections::HashMap<_, usize> = old.iter().enumerate().map(|(i, &p)| (quantise(p), i)).collect();
        let weights = std::mem::take(&mut self.weights);
        self.weights = new.iter().map(|&p| {
            if let Some(&i) = exact.get(&quantise(p)) {
                return weights.get(i).cloned().unwrap_or_default();
            }
            let nearest = old.iter().map(|q| q.distance(p)).fold(f32::INFINITY, f32::min);
            // Everything about as near as the nearest counts, nearer ones for more.
            let mut blend: Influences = Vec::new();
            for (i, q) in old.iter().enumerate() {
                let d = q.distance(p);
                if d > nearest * 1.2 + 1e-5 {
                    continue;
                }
                for &(bone, weight) in weights.get(i).map_or(&[][..], |w| w.as_slice()) {
                    let share = weight / (d + 1e-4);
                    match blend.iter_mut().find(|w| w.0 == bone) {
                        Some(w) => w.1 += share,
                        None => blend.push((bone, share)),
                    }
                }
            }
            blend.sort_by(|a, b| b.1.total_cmp(&a.1));
            blend.truncate(4);
            normalize(&mut blend);
            blend.retain(|w| w.1 > 1e-3);
            normalize(&mut blend);
            blend
        }).collect();
    }

    // ------------------------------------------------------- animation

    /// The pose flipped left to right: every bone takes the mirrored pose of its partner on
    /// the other side (found by name), or of itself if it has none. `normal` is the way the
    /// mirror faces.
    pub fn mirrored_pose(&self, poses: &[Pose], normal: Vec3) -> Vec<Pose> {
        (0..self.bones.len()).map(|i| {
            let partner = self.partner(i).unwrap_or(i);
            poses.get(partner).copied().unwrap_or_default().mirrored(normal)
        }).collect()
    }
}

fn normalize(influences: &mut Influences) {
    let total: f32 = influences.iter().map(|w| w.1).sum();
    if total > 1e-6 {
        for w in influences.iter_mut() {
            w.1 /= total;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A two-bone arm along +Y: "Upper" from 0 to 1, "Lower" from 1 to 2.
    fn arm() -> Rig {
        let mut rig = Rig::default();
        let upper = rig.add_bone("Upper", None, Vec3::ZERO, Vec3::Y);
        rig.add_bone("Lower", Some(upper), Vec3::Y, Vec3::Y * 2.0);
        rig
    }

    fn near(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-4
    }

    #[test]
    fn rest_pose_changes_nothing() {
        let rig = arm();
        for m in rig.skin_matrices(&[]) {
            assert!(m.abs_diff_eq(Affine3A::IDENTITY, 1e-6));
        }
        assert_eq!(rig.posed_bones(&[])[1], (Vec3::Y, Vec3::Y * 2.0));
    }

    #[test]
    fn turning_a_bone_carries_its_children() {
        let rig = arm();
        // Bend the elbow 90 degrees about Z: the forearm now points along -X.
        let bend = Pose { rot: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2), ..Pose::REST };
        let bones = rig.posed_bones(&[Pose::REST, bend]);
        assert!(near(bones[1].0, Vec3::Y) && near(bones[1].1, Vec3::new(-1.0, 1.0, 0.0)));
        // Turn the shoulder instead: the whole arm swings, elbow included.
        let bones = rig.posed_bones(&[bend, Pose::REST]);
        assert!(near(bones[1].0, Vec3::new(-1.0, 0.0, 0.0)) && near(bones[1].1, Vec3::new(-2.0, 0.0, 0.0)));
        assert!(rig.parent_rotation(1, &[bend, Pose::REST]).dot(bend.rot).abs() > 0.99999);
    }

    #[test]
    fn skinning_follows_the_weights() {
        let mut rig = arm();
        let mut mesh = Mesh::default();
        mesh.positions = vec![Vec3::new(0.0, 0.5, 0.0), Vec3::new(0.0, 1.5, 0.0), Vec3::new(0.0, 1.0, 0.0), Vec3::new(5.0, 5.0, 5.0)];
        rig.weights = vec![vec![(0, 1.0)], vec![(1, 1.0)], vec![(0, 0.5), (1, 0.5)], vec![]];
        let bend = Pose { rot: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2), ..Pose::REST };
        let out = rig.skinned(&mesh, &[Pose::REST, bend]);
        assert!(near(out[0], mesh.positions[0]));
        assert!(near(out[1], Vec3::new(-0.5, 1.0, 0.0)));
        // On the joint itself both bones agree.
        assert!(near(out[2], Vec3::Y));
        // No weights: left alone.
        assert!(near(out[3], mesh.positions[3]));
    }

    #[test]
    fn automatic_weights() {
        let mut rig = arm();
        let mut mesh = Mesh::default();
        mesh.positions = vec![Vec3::new(0.2, 0.3, 0.0), Vec3::new(0.2, 1.7, 0.0), Vec3::new(0.2, 1.0, 0.0)];
        rig.auto_weights(&mesh, 1);
        assert_eq!(rig.weights[0], vec![(0, 1.0)]);
        assert_eq!(rig.weights[1], vec![(1, 1.0)]);
        assert_eq!(rig.weights[2].len(), 1);
        rig.auto_weights(&mesh, 2);
        // Clearly nearer one bone: that bone alone. Level with the joint: shared.
        assert_eq!(rig.weights[0].len(), 1);
        assert_eq!(rig.weights[2].len(), 2);
        assert!((rig.weights[2].iter().map(|w| w.1).sum::<f32>() - 1.0).abs() < 1e-5);
        assert_eq!(rig.unweighted(3), 0);
    }

    #[test]
    fn automatic_weights_respect_separate_pieces_and_joints() {
        // A body with a separate arm box beside it; the arm bone starts just outside the body.
        let mut mesh = Mesh::cube().translated(Vec3::new(0.0, 0.5, 0.0));
        let body = mesh.positions.len();
        let mut arm = Mesh::cube();
        for p in &mut arm.positions {
            *p = Vec3::new(p.x + 1.0, p.y * 0.2 + 0.9, p.z * 0.2);
        }
        mesh.append(&arm);
        let mut rig = Rig::default();
        rig.add_bone("Spine", None, Vec3::ZERO, Vec3::Y);
        rig.add_bone("Arm", Some(0), Vec3::new(0.55, 0.9, 0.0), Vec3::new(1.5, 0.9, 0.0));
        rig.auto_weights(&mesh, 1);
        // The body's corners next to the shoulder stay with the spine, and the whole arm
        // (its end cap behind the joint included) goes with the arm bone.
        assert!((0..body).all(|v| rig.weights[v] == vec![(0, 1.0)]), "{:?}", &rig.weights[..body]);
        assert!((body..mesh.positions.len()).all(|v| rig.weights[v] == vec![(1, 1.0)]));
        // One welded piece: a vertex behind a child bone's joint stays with the parent.
        let mut one = Mesh::default();
        one.positions = vec![Vec3::new(0.2, 0.95, 0.0), Vec3::new(0.2, 1.3, 0.0), Vec3::new(0.2, 0.2, 0.0)];
        one.faces.push(crate::mesh::Face { verts: vec![0, 1, 2], uvs: vec![glam::Vec2::ZERO; 3] });
        let mut rig = self::tests::arm();
        rig.bones[0].tail = Vec3::new(0.0, 0.8, 0.0); // a gap between the bones
        rig.auto_weights(&one, 1);
        assert_eq!(rig.weights[0], vec![(0, 1.0)]);
        assert_eq!(rig.weights[1], vec![(1, 1.0)]);
    }

    #[test]
    fn setting_a_weight_rescales_the_others() {
        let mut rig = arm();
        rig.weights = vec![vec![(0, 1.0)]];
        rig.set_weight([0], 1, 0.25, 1);
        assert!((rig.weight_of(0, 1) - 0.25).abs() < 1e-5 && (rig.weight_of(0, 0) - 0.75).abs() < 1e-5);
        rig.set_weight([0], 1, 1.0, 1);
        assert_eq!(rig.weights[0], vec![(1, 1.0)]);
        // Weight 0 on a vertex's only bone leaves it unweighted.
        rig.set_weight([0], 1, 0.0, 1);
        assert!(rig.weights[0].is_empty());
        // Vertices beyond the stored list are grown into.
        rig.set_weight([2], 0, 1.0, 3);
        assert_eq!(rig.weights.len(), 3);
        assert_eq!(rig.unweighted(3), 2);
    }

    #[test]
    fn removing_a_bone_keeps_things_consistent() {
        let mut rig = arm();
        let hand = rig.add_bone("Hand", Some(1), Vec3::Y * 2.0, Vec3::Y * 2.5);
        rig.clips.push(Clip::new("Wave", 3));
        rig.clips[0].set_key(hand, 4, Pose::REST, None);
        rig.weights = vec![vec![(1, 1.0)], vec![(2, 1.0)], vec![(1, 0.5), (2, 0.5)]];
        rig.remove_bone(1);
        assert_eq!(rig.bones.len(), 2);
        assert_eq!(rig.bones[1].name, "Hand");
        assert_eq!(rig.bones[1].parent, Some(0));
        // The removed bone's vertices went to its parent; the hand's index moved down.
        assert_eq!(rig.weights, vec![vec![(0, 1.0)], vec![(1, 1.0)], vec![(1, 1.0)]]);
        assert_eq!(rig.clips[0].tracks.len(), 2);
        assert_eq!(rig.clips[0].tracks[1].len(), 1);
        assert!(rig.would_loop(0, 1) && !rig.would_loop(1, 0));
    }

    #[test]
    fn keys_and_easing() {
        let mut clip = Clip::new("Test", 1);
        assert_eq!(clip.sample(0, 3.0), Pose::REST);
        let at = |x: f32| Pose { pos: Vec3::new(x, 0.0, 0.0), ..Pose::REST };
        clip.set_key(0, 10, at(10.0), None);
        clip.set_key(0, 0, at(0.0), None);
        clip.set_key(0, 20, at(0.0), None);
        assert_eq!(clip.tracks[0].iter().map(|k| k.frame).collect::<Vec<_>>(), vec![0, 10, 20]);
        assert_eq!(clip.key_frames(), vec![0, 10, 20]);
        // Linear by default; held outside the keyed range.
        assert!((clip.sample(0, 2.5).pos.x - 2.5).abs() < 1e-5);
        assert!((clip.sample(0, -5.0).pos.x).abs() < 1e-5 && (clip.sample(0, 99.0).pos.x).abs() < 1e-5);
        // Smooth starts slower than linear and meets it half way.
        clip.set_key(0, 0, at(0.0), Some(Ease::Smooth));
        assert!(clip.sample(0, 2.5).pos.x < 2.5);
        assert!((clip.sample(0, 5.0).pos.x - 5.0).abs() < 1e-4);
        // Step holds until the next key.
        clip.set_key(0, 0, at(0.0), Some(Ease::Step));
        assert_eq!(clip.sample(0, 9.9).pos.x, 0.0);
        assert_eq!(clip.sample(0, 10.0).pos.x, 10.0);
        // Replacing a key keeps its easing; a new key copies the one before it.
        clip.set_key(0, 0, at(1.0), None);
        assert_eq!(clip.key_at(0, 0).unwrap().ease, Ease::Step);
        clip.set_key(0, 5, at(5.0), None);
        assert_eq!(clip.key_at(0, 5).unwrap().ease, Ease::Step);
        assert!(clip.remove_key(0, 5) && !clip.remove_key(0, 5));
    }

    #[test]
    fn mirroring() {
        assert_eq!(mirror_name("Arm.L").as_deref(), Some("Arm.R"));
        assert_eq!(mirror_name("leg_R").as_deref(), Some("leg_L"));
        assert_eq!(mirror_name("LeftHand").as_deref(), Some("RightHand"));
        assert_eq!(mirror_name("Spine"), None);
        let mut rig = Rig::default();
        rig.add_bone("Spine", None, Vec3::ZERO, Vec3::Y);
        rig.add_bone("Arm.L", Some(0), Vec3::new(1.0, 1.0, 0.0), Vec3::new(2.0, 1.0, 0.0));
        rig.add_bone("Arm.R", Some(0), Vec3::new(-1.0, 1.0, 0.0), Vec3::new(-2.0, 1.0, 0.0));
        // Raise the left arm (turn about Z); mirrored, the right arm rises instead.
        let raise = Pose { rot: Quat::from_rotation_z(0.5), ..Pose::REST };
        let poses = [Pose::REST, raise, Pose::REST];
        let mirrored = rig.mirrored_pose(&poses, Vec3::X);
        assert!(mirrored[1].is_rest());
        let (before, after) = (rig.posed_bones(&poses), rig.posed_bones(&mirrored));
        let flip = |p: Vec3| Vec3::new(-p.x, p.y, p.z);
        assert!(near(after[2].1, flip(before[1].1)), "{} vs {}", after[2].1, flip(before[1].1));
        assert!(near(after[1].1, flip(before[2].1)));
    }

    #[test]
    fn symmetry_tools() {
        let mirror = Mirror::new(Vec3::ZERO, Vec3::X);
        let mut rig = Rig::default();
        rig.add_bone("Spine", None, Vec3::ZERO, Vec3::Y);
        let arm = rig.add_bone("Arm.L", Some(0), Vec3::new(0.5, 1.0, 0.0), Vec3::new(1.5, 1.0, 0.0));
        rig.add_bone("Hand.L", Some(arm), Vec3::new(1.5, 1.0, 0.0), Vec3::new(2.0, 1.0, 0.0));
        // Bones off to one side get a side in their name; the one in the middle does not.
        rig.bones[arm].name = "Arm".into();
        assert_eq!(rig.unsided(&mirror, 0.05), vec![(arm, true)]);
        assert_eq!(rig.name_sides(&mirror, 0.05), 1);
        assert_eq!(rig.bones[arm].name, "Arm.L");
        assert_eq!(rig.symmetrize(&mirror, None), (2, 0));
        let (arm_r, hand_r) = (rig.partner(arm).unwrap(), rig.bones.iter().position(|b| b.name == "Hand.R").unwrap());
        assert_eq!(rig.bones[arm_r].parent, Some(0));
        assert_eq!(rig.bones[hand_r].parent, Some(arm_r));
        assert!(near(rig.bones[hand_r].tail, Vec3::new(-2.0, 1.0, 0.0)));
        // Nothing new the second time; moving the left arm and naming it as the source updates the right.
        assert_eq!(rig.symmetrize(&mirror, None), (0, 0));
        rig.bones[arm].tail.y = 2.0;
        assert_eq!(rig.symmetrize(&mirror, Some(arm)), (0, 1));
        assert!(near(rig.bones[arm_r].tail, Vec3::new(-1.5, 2.0, 0.0)));

        // Weights: the left half painted, the right half copied from it with the bones swapped.
        let positions = vec![Vec3::new(1.0, 1.0, 0.0), Vec3::new(-1.0, 1.0, 0.0), Vec3::new(0.0, 0.5, 0.0), Vec3::new(-3.0, 0.0, 0.0)];
        assert_eq!(mirror_vertices(&positions, &mirror), vec![Some(1), Some(0), Some(2), None]);
        rig.weights = vec![vec![(arm as u32, 0.75), (0, 0.25)], vec![], vec![(0, 1.0)], vec![]];
        assert_eq!(rig.mirror_weights(&positions, &mirror, true), 1);
        assert_eq!(rig.weights[1], vec![(arm_r as u32, 0.75), (0, 0.25)]);
        assert_eq!(rig.weights[2], vec![(0, 1.0)]);
    }

    #[test]
    fn bone_axes_and_object_moves() {
        let mut rig = arm();
        assert_eq!(rig.bone_axes(0), [Vec3::X, Vec3::Y, Vec3::Z]);
        rig.add_bone("Side", None, Vec3::ZERO, Vec3::X);
        let [x, y, z] = rig.bone_axes(2);
        assert!(near(y, Vec3::X) && x.dot(y).abs() < 1e-6 && near(x.cross(y), z));
        // Turning the whole object a quarter turn about Y carries bones and keyed poses along.
        rig.clips.push(Clip::new("Nod", 3));
        rig.clips[0].set_key(1, 0, Pose { rot: Quat::from_rotation_x(0.5), pos: Vec3::X, ..Pose::REST }, None);
        let turn = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
        rig.transform(|p| turn * p + Vec3::Y, turn, Vec3::ONE);
        assert!(near(rig.bones[2].tail, Vec3::new(0.0, 1.0, -1.0)));
        let key = rig.clips[0].tracks[1][0].pose;
        assert!(key.rot.dot(Quat::from_rotation_z(-0.5)).abs() > 0.9999);
        assert!(near(key.pos, Vec3::new(0.0, 0.0, -1.0)));
    }

    #[test]
    fn whole_object_transforms_are_recognised() {
        let cube = Mesh::cube().positions;
        let turn = Affine3A::from_scale_rotation_translation(Vec3::new(1.0, 2.0, 1.0), Quat::from_rotation_y(0.7), Vec3::new(3.0, -1.0, 0.5));
        let moved: Vec<Vec3> = cube.iter().map(|&p| turn.transform_point3(p)).collect();
        let found = fit_transform(&cube, &moved).unwrap();
        assert!(near(found.transform_point3(Vec3::new(0.3, 5.0, -2.0)), turn.transform_point3(Vec3::new(0.3, 5.0, -2.0))));
        // A flat mesh turned out of its plane still gives a proper turn.
        let flat = Mesh::plane().positions;
        let spin = Affine3A::from_rotation_x(1.1);
        let found = fit_transform(&flat, &flat.iter().map(|&p| spin.transform_point3(p)).collect::<Vec<_>>()).unwrap();
        assert!(near(found.transform_point3(Vec3::new(0.2, 1.0, 0.4)), spin.transform_point3(Vec3::new(0.2, 1.0, 0.4))));
        // One vertex pulled away is an edit, not a transform.
        let mut edited = cube.clone();
        edited[3] += Vec3::X;
        assert!(fit_transform(&cube, &edited).is_none());
        // Tree order and counts.
        let mut rig = arm();
        rig.add_bone("Side", Some(0), Vec3::ZERO, Vec3::X);
        rig.add_bone("Tip", Some(1), Vec3::Y * 2.0, Vec3::Y * 3.0);
        assert_eq!(rig.tree(), vec![(0, 0), (1, 1), (3, 2), (2, 1)]);
        rig.weights = vec![vec![(0, 0.5), (3, 0.5)], vec![(3, 1.0)]];
        assert_eq!(rig.vertex_counts(), vec![1, 0, 0, 2]);
        assert_eq!(rig.nearest_bone(Vec3::new(0.1, 2.6, 0.0)), Some(3));
    }

    #[test]
    fn moving_keys() {
        let mut clip = Clip::new("Test", 2);
        let at = |x: f32| Pose { pos: Vec3::new(x, 0.0, 0.0), ..Pose::REST };
        clip.set_key(0, 0, at(0.0), None);
        clip.set_key(0, 4, at(4.0), None);
        clip.set_key(1, 4, at(40.0), None);
        clip.set_key(0, 8, at(8.0), None);
        // Onto an occupied frame: the moved key replaces what was there.
        assert_eq!(clip.move_keys(4, 8, None), 2);
        assert_eq!(clip.tracks[0].iter().map(|k| (k.frame, k.pose.pos.x)).collect::<Vec<_>>(), vec![(0, 0.0), (8, 4.0)]);
        assert_eq!(clip.tracks[1][0].frame, 8);
        assert_eq!(clip.move_keys(8, 2, Some(1)), 1);
        assert_eq!((clip.tracks[0][1].frame, clip.tracks[1][0].frame), (8, 2));
    }

    #[test]
    fn weights_survive_renumbering() {
        let mut rig = arm();
        let old = vec![Vec3::ZERO, Vec3::Y, Vec3::Y * 2.0];
        rig.weights = vec![vec![(0, 1.0)], vec![(0, 0.5), (1, 0.5)], vec![(1, 1.0)]];
        // Vertex 0 deleted, the others moved down, and a new vertex added near the top.
        let new = vec![Vec3::Y, Vec3::Y * 2.0, Vec3::new(0.1, 2.1, 0.0)];
        rig.remap_weights(&old, &new);
        assert_eq!(rig.weights, vec![vec![(0, 0.5), (1, 0.5)], vec![(1, 1.0)], vec![(1, 1.0)]]);
        // A vertex cut into the middle of an edge lands between the weights of its two ends.
        let mut rig = arm();
        rig.weights = vec![vec![(0, 1.0)], vec![(1, 1.0)]];
        rig.remap_weights(&[Vec3::ZERO, Vec3::Y * 2.0], &[Vec3::ZERO, Vec3::Y * 2.0, Vec3::Y]);
        assert!((rig.weight_of(2, 0) - 0.5).abs() < 1e-4 && (rig.weight_of(2, 1) - 0.5).abs() < 1e-4);
    }
}
