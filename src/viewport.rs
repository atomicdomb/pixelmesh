//! 3D viewport: navigation, picking, the move-arrow gizmo, modal
//! move/rotate/scale and frame building.

use crate::app::{edge_key, App, Edge, SelMode, SelectTool};
use crate::render::{Batch, FrameData, Layer};
use eframe::egui::{self, Color32, Key, PointerButton, Pos2, Sense, Stroke};
use eframe::egui_glow;
use glam::{Quat, Vec3};
use pixelmesh::mesh::{mix, EdgeRing, Mesh};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ModalKind {
    Grab,
    Rotate,
    Scale,
}

/// A transform in progress. Started from the keyboard it is Blender-style
/// (move the mouse, click to confirm); started from a gizmo arrow it is a
/// plain drag that ends when the button is released.
pub struct Modal {
    kind: ModalKind,
    /// Constraint direction (world axis, or the normal when extruding).
    axis: Option<Vec3>,
    axis_name: &'static str,
    /// (object, vertex) pairs being moved, parallel to `orig`.
    targets: Vec<(usize, u32)>,
    /// Object mode: (object, original origin, original rotation) of the objects being transformed.
    objs: Vec<(usize, Vec3, Vec3)>,
    orig: Vec<Vec3>,
    pivot: Vec3,
    start_mouse: Option<Pos2>,
    readout: String,
    /// True for gizmo drags: confirm on mouse release.
    drag: bool,
    /// The gizmo handle this drag started from.
    grabbed: Option<Handle>,
    /// Axes switched on with Shift+X / Y / Z (indices into `mask_axes`); two of them make a plane.
    mask: [bool; 3],
    mask_axes: [Vec3; 3],
}

impl Modal {
    /// The two directions of the plane picked with Shift+axis keys, if exactly two are on.
    fn plane(&self) -> Option<[Vec3; 2]> {
        let on: Vec<Vec3> = (0..3).filter(|&i| self.mask[i]).map(|i| self.mask_axes[i]).collect();
        (on.len() == 2).then(|| [on[0], on[1]])
    }
}

/// Knife tool state: the vertex the next cut starts from, and how many cuts were made.
#[derive(Default)]
pub struct Knife {
    last: Option<u32>,
    cuts: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Inset,
    Bevel,
}

/// An inset or bevel being sized: every frame the operation is re-applied to
/// `base` (the mesh as it was) with the amount taken from the mouse.
pub struct OpModal {
    kind: OpKind,
    base: Mesh,
    faces: BTreeSet<usize>,
    edges: BTreeSet<(u32, u32)>,
    start_mouse: Option<Pos2>,
    value: f32,
    /// Bevel: bands across the strip (1 = a flat chamfer, more = rounded).
    pub segments: u32,
    /// Chosen from the side panel: nothing happens until the mouse is pressed in the 3D view.
    pub armed: bool,
    /// Started by that press: sized while the button is held, confirmed on release.
    drag: bool,
}

impl OpModal {
    /// True while this tool is selected and waiting to be dragged in the 3D view.
    pub fn waiting(&self, kind: OpKind) -> bool {
        self.armed && self.kind == kind
    }

    pub fn new(kind: OpKind, base: Mesh, faces: BTreeSet<usize>, edges: BTreeSet<(u32, u32)>) -> Self {
        OpModal { kind, base, faces, edges, start_mouse: None, value: 0.0, segments: 1, armed: false, drag: false }
    }
}

/// A loop cut being placed: first hover an edge and click, then (for a single cut) slide it and click again.
pub struct LoopCut {
    cuts: usize,
    /// Set once the ring is chosen: the ring and the edge the slide is measured along.
    slide: Option<(EdgeRing, (u32, u32))>,
    t: f32,
}

impl LoopCut {
    pub fn new() -> Self {
        LoopCut { cuts: 1, slide: None, t: 0.5 }
    }
}

/// Lines and points to draw over the scene (loop cut preview).
#[derive(Default)]
struct Preview {
    lines: Vec<[Vec3; 2]>,
    points: Vec<Vec3>,
}

/// Ready-to-draw data for one mesh, reused for as long as the mesh does not change
/// (and shared by objects with identical meshes).
pub struct ObjGeom {
    /// Triangle vertices in the renderer's interleaved format, untinted.
    tris: Vec<f32>,
    edges: Vec<[Vec3; 2]>,
}

/// Tint for the texel density check: nothing when the face matches `target` pixels per unit,
/// blue when it has too few pixels (stretched), red when it has too many.
fn density_tint(mesh: &Mesh, face: usize, (target, tex): (f32, glam::Vec2)) -> [f32; 4] {
    let Some(density) = mesh.face_density(face, tex) else { return [0.0; 4] };
    let off = (density / target.max(1e-3)).max(1e-4).log2();
    // Within about 5% counts as matching.
    if off.abs() < 0.07 {
        return [0.0; 4];
    }
    let strength = (0.3 + off.abs() * 0.3).min(0.75);
    if off < 0.0 { [0.15, 0.4, 1.0, strength] } else { [1.0, 0.2, 0.15, strength] }
}

impl ObjGeom {
    fn build(mesh: &Mesh, density: Option<(f32, glam::Vec2)>) -> Self {
        let mut batch = Batch::default();
        for (fi, face) in mesh.faces.iter().enumerate() {
            let normal = mesh.face_normal(fi);
            let tint = density.map_or([0.0; 4], |d| density_tint(mesh, fi, d));
            for tri in mesh.triangulate(fi) {
                for c in tri {
                    batch.push(mesh.positions[face.verts[c] as usize], normal, face.uvs[c], tint);
                }
            }
        }
        let edges = mesh.edges().into_iter().map(|(a, b)| [mesh.positions[a as usize], mesh.positions[b as usize]]).collect();
        ObjGeom { tris: batch.data, edges }
    }
}

/// A selection of whatever the current mode selects.
#[derive(Clone, Default)]
pub struct Sel {
    objects: BTreeSet<usize>,
    verts: BTreeSet<u32>,
    edges: BTreeSet<Edge>,
    faces: BTreeSet<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelOp {
    Replace,
    Add,
    Subtract,
}

/// A box or circle selection drag in progress.
pub struct Region {
    start: Pos2,
    op: SelOp,
    /// Selection when the drag began (the box is re-applied to it every frame).
    base: Sel,
}

fn combine(base: &Sel, hits: &Sel, op: SelOp) -> Sel {
    fn set<T: Ord + Copy>(a: &BTreeSet<T>, b: &BTreeSet<T>, op: SelOp) -> BTreeSet<T> {
        match op {
            SelOp::Replace => b.clone(),
            SelOp::Add => a.union(b).copied().collect(),
            SelOp::Subtract => a.difference(b).copied().collect(),
        }
    }
    Sel {
        objects: set(&base.objects, &hits.objects, op),
        verts: set(&base.verts, &hits.verts, op),
        edges: set(&base.edges, &hits.edges, op),
        faces: set(&base.faces, &hits.faces, op),
    }
}

/// What a modal transform does to a point this frame.
enum Xf {
    Translate(Vec3),
    Rotate(Quat),
    /// Scale factor, optionally only along one direction.
    Scale(f32, Option<Vec3>),
    /// Scale along two directions at once, leaving the third alone.
    Scale2(f32, Vec3, Vec3),
}

impl Xf {
    fn apply(&self, pivot: Vec3, p: Vec3) -> Vec3 {
        match *self {
            Xf::Translate(d) => p + d,
            Xf::Rotate(q) => pivot + q * (p - pivot),
            Xf::Scale(s, None) => pivot + (p - pivot) * s,
            Xf::Scale(s, Some(a)) => {
                let d = p - pivot;
                pivot + d + a * d.dot(a) * (s - 1.0)
            }
            Xf::Scale2(s, a, b) => {
                let d = p - pivot;
                pivot + d + (a * d.dot(a) + b * d.dot(b)) * (s - 1.0)
            }
        }
    }
}

/// Screen-space layout of the three move arrows.
struct Gizmo {
    kind: ModalKind,
    centre: Pos2,
    /// Arrow / scale-handle tips for X, Y, Z; None when the axis points (almost) straight at the camera.
    tips: [Option<Pos2>; 3],
    /// Rotation rings for X, Y, Z as screen polylines; each point says whether it is on the near side.
    rings: [Vec<(Pos2, bool)>; 3],
    /// Directions the three handles point in (world axes, or the object's own).
    axes: [Vec3; 3],
}

/// The part of the gizmo under the cursor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Handle {
    Axis(usize),
    /// The middle: free move, or uniform scale.
    Centre,
}

const ORANGE: [f32; 4] = [1.0, 0.55, 0.1, 1.0];
const AXES: [(Vec3, &str, Color32); 3] = [
    (Vec3::X, "X", Color32::from_rgb(235, 80, 80)),
    (Vec3::Y, "Y", Color32::from_rgb(110, 205, 70)),
    (Vec3::Z, "Z", Color32::from_rgb(80, 140, 250)),
];
const ARROW_PX: f32 = 85.0;

impl App {
    pub fn start_modal(&mut self, kind: ModalKind, axis: Option<Vec3>) {
        if self.transform_targets().is_empty() && self.transform_objects().is_empty() {
            self.status = "Nothing selected.".into();
            return;
        }
        if self.sel_mode == SelMode::Object && self.origin_only && kind != ModalKind::Grab {
            self.status = "\"Origin\" is on: only moving applies to origins. Turn it off to rotate or scale the object.".into();
            return;
        }
        self.push_undo();
        self.start_modal_no_undo(kind, axis);
    }

    pub fn start_modal_no_undo(&mut self, kind: ModalKind, axis: Option<Vec3>) {
        let targets = self.transform_targets();
        let objs: Vec<(usize, Vec3, Vec3)> = self.transform_objects().into_iter().map(|i| (i, self.objects[i].origin, self.objects[i].rotation)).collect();
        if targets.is_empty() && objs.is_empty() {
            return;
        }
        let orig: Vec<Vec3> = targets.iter().map(|&(o, v)| self.objects[o].mesh.positions[v as usize]).collect();
        let Some(pivot) = self.selection_pivot() else { return };
        self.modal = Some(Modal {
            kind,
            axis,
            axis_name: if axis.is_some() { "normal" } else { "" },
            targets,
            objs,
            orig,
            pivot,
            start_mouse: None,
            readout: String::new(),
            drag: false,
            grabbed: None,
            mask: [false; 3],
            mask_axes: [Vec3::X, Vec3::Y, Vec3::Z],
        });
    }

    /// Pivot for a set of points: the bounding-box centre for whole objects
    /// (so it sits in the middle of the shape), the average for vertices / faces.
    fn pivot_of(&self, pts: &[Vec3]) -> Vec3 {
        if self.sel_mode == SelMode::Object {
            let lo = pts.iter().fold(Vec3::splat(f32::MAX), |a, p| a.min(*p));
            let hi = pts.iter().fold(Vec3::splat(f32::MIN), |a, p| a.max(*p));
            (lo + hi) * 0.5
        } else {
            pts.iter().copied().sum::<Vec3>() / pts.len().max(1) as f32
        }
    }

    /// Centre of whatever the transform tools would act on. A single object turns about its origin.
    fn selection_pivot(&self) -> Option<Vec3> {
        let objs = self.transform_objects();
        if objs.len() == 1 {
            return Some(self.objects[objs[0]].origin);
        }
        let targets = self.transform_targets();
        if targets.is_empty() {
            // "Origin only" with several objects: the middle of their origins.
            return (!objs.is_empty()).then(|| objs.iter().map(|&i| self.objects[i].origin).sum::<Vec3>() / objs.len() as f32);
        }
        if self.sel_mode != SelMode::Object && !self.objects.get(self.active).is_some_and(|o| o.visible) {
            return None;
        }
        let pts: Vec<Vec3> = targets.iter().map(|&(o, v)| self.objects[o].mesh.positions[v as usize]).collect();
        Some(self.pivot_of(&pts))
    }

    /// Directions of the X / Y / Z handles: the world's axes, or with "Local axes" on the active object's own.
    pub fn gizmo_axes(&self) -> [Vec3; 3] {
        let q = match self.objects.get(self.active) {
            Some(obj) if self.gizmo_local => pixelmesh::xform::euler_quat(obj.rotation),
            _ => Quat::IDENTITY,
        };
        [q * Vec3::X, q * Vec3::Y, q * Vec3::Z]
    }

    fn gizmo(&self, rect: egui::Rect) -> Option<Gizmo> {
        let pivot = self.selection_pivot()?;
        let centre = self.camera.project(rect, pivot)?;
        let len = self.camera.units_per_pixel(rect, pivot) * ARROW_PX;
        // Origins can only be moved, so "origin only" always shows the arrows.
        let kind = if self.sel_mode == SelMode::Object && self.origin_only { ModalKind::Grab } else { self.gizmo_kind };
        let axes = self.gizmo_axes();
        let tips = axes.map(|axis| {
            self.camera.project(rect, pivot + axis * len).filter(|tip| tip.distance(centre) > 14.0)
        });
        let mut rings: [Vec<(Pos2, bool)>; 3] = Default::default();
        if kind == ModalKind::Rotate {
            let toward_viewer = (self.camera.eye() - pivot).normalize_or(self.camera.back());
            for (i, axis) in axes.iter().enumerate() {
                let u = axis.any_orthonormal_vector();
                let v = axis.cross(u);
                for k in 0..=64 {
                    let a = k as f32 / 64.0 * std::f32::consts::TAU;
                    let dir = u * a.cos() + v * a.sin();
                    if let Some(p) = self.camera.project(rect, pivot + dir * len) {
                        rings[i].push((p, dir.dot(toward_viewer) >= -0.02));
                    }
                }
            }
        }
        Some(Gizmo { kind, centre, tips, rings, axes })
    }

    fn update_modal(&mut self, rect: egui::Rect, mouse: Pos2, snap: bool) {
        let Some(mut m) = self.modal.take() else { return };
        if let Some(xf) = self.modal_xf(&mut m, rect, mouse, snap) {
            for (i, &(o, v)) in m.targets.iter().enumerate() {
                self.objects[o].mesh.positions[v as usize] = xf.apply(m.pivot, m.orig[i]);
            }
            // Origins travel with their objects, and a rotation is added to the recorded orientation.
            for &(o, origin, rotation) in &m.objs {
                self.objects[o].origin = xf.apply(m.pivot, origin);
                if let Xf::Rotate(q) = xf {
                    self.objects[o].rotation = pixelmesh::xform::quat_euler(q * pixelmesh::xform::euler_quat(rotation));
                }
            }
        }
        self.modal = Some(m);
    }

    fn modal_xf(&self, m: &mut Modal, rect: egui::Rect, mouse: Pos2, snap: bool) -> Option<Xf> {
        let start = *m.start_mouse.get_or_insert(mouse);
        let cam = &self.camera;
        let toward_viewer = cam.back();
        let step = self.grid_snap;

        let plane = m.plane();
        Some(match m.kind {
            ModalKind::Grab if plane.is_some() => {
                // Two axes: slide in the plane they span.
                let [a, b] = plane.unwrap();
                let normal = a.cross(b).normalize_or(toward_viewer);
                let mut d = if normal.dot(toward_viewer).abs() > 0.08 {
                    plane_hit(m.pivot, normal, cam.ray(rect, mouse)) - plane_hit(m.pivot, normal, cam.ray(rect, start))
                } else {
                    // The plane is seen edge-on: take what can be seen of the mouse's movement.
                    let hit = |p: Pos2| plane_hit(m.pivot, toward_viewer, cam.ray(rect, p));
                    let free = hit(mouse) - hit(start);
                    free - normal * free.dot(normal)
                };
                let (mut da, mut db) = (d.dot(a), d.dot(b));
                if snap {
                    (da, db) = ((da / step).round() * step, (db / step).round() * step);
                }
                d = a * da + b * db;
                m.readout = format!("{da:.3}, {db:.3}");
                Xf::Translate(d)
            }
            ModalKind::Grab => Xf::Translate(match m.axis {
                Some(a) => {
                    let t = line_param(m.pivot, a, cam.ray(rect, mouse)) - line_param(m.pivot, a, cam.ray(rect, start));
                    let t = if snap { (t / step).round() * step } else { t };
                    m.readout = format!("{t:.3}");
                    a * t
                }
                None => {
                    let hit = |p: Pos2| plane_hit(m.pivot, toward_viewer, cam.ray(rect, p));
                    let mut d = hit(mouse) - hit(start);
                    if snap {
                        d = (d / step).round() * step;
                    }
                    m.readout = format!("{:.3}, {:.3}, {:.3}", d.x, d.y, d.z);
                    d
                }
            }),
            ModalKind::Rotate => {
                let centre = cam.project(rect, m.pivot)?;
                // With two axes picked, turn within their plane: about the third.
                let fixed = plane.map(|[a, b]| a.cross(b).normalize_or(toward_viewer)).or(m.axis);
                let axis = fixed.unwrap_or(toward_viewer);
                let mut angle = match fixed {
                    // About a fixed axis seen reasonably face-on: follow the cursor round that axis
                    // in the ring's own plane, so the geometry stays under the mouse.
                    Some(a) if a.dot(toward_viewer).abs() > 0.25 => {
                        let u = a.any_orthonormal_vector();
                        let v = a.cross(u);
                        let angle_of = |p: Pos2| {
                            let d = plane_hit(m.pivot, a, cam.ray(rect, p)) - m.pivot;
                            d.dot(v).atan2(d.dot(u))
                        };
                        let d = angle_of(mouse) - angle_of(start);
                        // Shortest way round.
                        (d + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI
                    }
                    // Otherwise (free rotation, or a ring seen edge-on): the angle swept on screen.
                    _ => {
                        let angle_of = |p: Pos2| (p.y - centre.y).atan2(p.x - centre.x);
                        // Screen Y points down, so a counter-clockwise turn on screen is a negative atan2 delta.
                        let screen = -(angle_of(mouse) - angle_of(start));
                        if axis.dot(toward_viewer) < 0.0 { -screen } else { screen }
                    }
                };
                if snap {
                    let step = 15f32.to_radians();
                    angle = (angle / step).round() * step;
                }
                m.readout = format!("{:.1}°", angle.to_degrees());
                Xf::Rotate(Quat::from_axis_angle(axis.normalize(), angle))
            }
            ModalKind::Scale => {
                let centre = cam.project(rect, m.pivot)?;
                let mut s = centre.distance(mouse) / centre.distance(start).max(1.0);
                if let (true, Some(a)) = (m.drag, m.axis) {
                    // Pulling a scale handle: how far along the axis the cursor is, relative to where it started.
                    let (t0, t1) = (line_param(m.pivot, a, cam.ray(rect, start)), line_param(m.pivot, a, cam.ray(rect, mouse)));
                    if t0.abs() > 1e-4 {
                        s = (t1 / t0).max(0.01);
                    }
                }
                if snap {
                    s = (s * 10.0).round() / 10.0;
                }
                m.readout = format!("×{s:.3}");
                match plane {
                    Some([a, b]) => Xf::Scale2(s, a, b),
                    None => Xf::Scale(s, m.axis),
                }
            }
        })
    }

    /// Inset / bevel: amount follows the mouse (right = more).
    fn op_step(&mut self, ui: &egui::Ui, resp: &egui::Response, rect: egui::Rect, mouse: Option<Pos2>, snap: bool, keys: bool) {
        let Some(mut op) = self.op.take() else { return };
        let key = |k: Key| keys && ui.input(|i| i.key_pressed(k));
        if key(Key::Escape) || resp.clicked_by(PointerButton::Secondary) {
            self.revert_last();
            return;
        }
        if op.kind == OpKind::Bevel {
            let digits = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
            if let Some(n) = digits.iter().position(|&k| key(k)) {
                op.segments = n as u32 + 1;
                self.bevel_segments = op.segments;
            }
        }
        let (pressed, down) = ui.input(|i| (i.pointer.button_pressed(PointerButton::Primary), i.pointer.button_down(PointerButton::Primary)));
        if op.armed {
            // The tool was picked in the side panel: it starts with a press in the 3D view.
            match mouse.filter(|_| pressed && resp.hovered()) {
                Some(at) => {
                    op.armed = false;
                    op.drag = true;
                    op.start_mouse = Some(at);
                }
                None => {
                    self.op = Some(op);
                    return;
                }
            }
        }
        if let Some(mouse) = mouse {
            let start = *op.start_mouse.get_or_insert(mouse);
            // Scale mouse travel by the zoom level at the selection so the feel is the same near and far.
            let verts: BTreeSet<u32> = op.base.verts_of_faces(&op.faces).into_iter().chain(op.edges.iter().flat_map(|&(a, b)| [a, b])).collect();
            let pivot = verts.iter().map(|&v| op.base.positions[v as usize]).sum::<Vec3>() / verts.len().max(1) as f32;
            let mut value = ((mouse.x - start.x) * self.camera.units_per_pixel(rect, pivot)).max(0.0);
            if snap {
                value = (value / self.grid_snap).round() * self.grid_snap;
            }
            op.value = value;
            let mut mesh = op.base.clone();
            let result_faces = match op.kind {
                OpKind::Inset => {
                    mesh.inset_faces(&op.faces, value);
                    op.faces.clone()
                }
                OpKind::Bevel => mesh.bevel_edges_rounded(&op.edges, value, op.segments),
            };
            // Keep the selection valid for the rebuilt mesh: the inset faces, or the new bevel faces.
            let fallback = if op.kind == OpKind::Inset || value > 0.0 { result_faces } else { BTreeSet::new() };
            *self.mesh_mut() = mesh;
            self.select_faces(fallback);
        }
        let confirmed = if op.drag { !down } else { resp.clicked_by(PointerButton::Primary) };
        if key(Key::Enter) || confirmed {
            if op.value <= 0.0 {
                // Nothing was changed: drop the undo step again.
                self.revert_last();
            }
            return;
        }
        self.op = Some(op);
    }

    /// Where the knife would cut for a cursor position: a point on the nearest edge, snapped to
    /// the edge's ends when close to them. Returns (edge, fraction along it, point, vertex if snapped).
    fn knife_target(&self, rect: egui::Rect, pos: Pos2, midpoint: bool) -> Option<((u32, u32), f32, Vec3, Option<u32>)> {
        let (a, b) = self.edge_near(rect, pos, 16.0)?;
        let mesh = self.mesh();
        let (pa, pb) = (mesh.positions[a as usize], mesh.positions[b as usize]);
        let near = |p: Vec3| self.camera.project(rect, p).is_some_and(|sp| sp.distance(pos) <= 9.0);
        if midpoint {
            return Some(((a, b), 0.5, pa.lerp(pb, 0.5), None));
        }
        if near(pa) {
            return Some(((a, b), 0.0, pa, Some(a)));
        }
        if near(pb) {
            return Some(((a, b), 1.0, pb, Some(b)));
        }
        let t = line_param(pa, pb - pa, self.camera.ray(rect, pos)).clamp(0.02, 0.98);
        Some(((a, b), t, pa.lerp(pb, t), None))
    }

    /// Knife: each click puts a point on an edge and cuts the face between it and the last point.
    fn knife_step(&mut self, ui: &egui::Ui, resp: &egui::Response, rect: egui::Rect, mouse: Option<Pos2>, keys: bool) -> Preview {
        let Some(mut knife) = self.knife.take() else { return Preview::default() };
        let key = |k: Key| keys && ui.input(|i| i.key_pressed(k));
        if key(Key::Escape) {
            // Throw the cuts away.
            self.revert_last();
            self.status = "Knife cancelled.".into();
            return Preview::default();
        }
        if key(Key::Enter) || resp.clicked_by(PointerButton::Secondary) {
            if knife.cuts == 0 {
                self.revert_last();
            } else {
                self.status = format!("Knife: {} cut(s).", knife.cuts);
            }
            return Preview::default();
        }
        let midpoint = ui.input(|i| i.modifiers.command);
        let target = mouse.filter(|m| rect.contains(*m)).and_then(|m| self.knife_target(rect, m, midpoint));
        let mut preview = Preview::default();
        if let Some(last) = knife.last.and_then(|v| self.mesh().positions.get(v as usize).copied()) {
            preview.points.push(last);
            // A line to where the cut would end, or just to the cursor while it is not on an edge.
            let end = target.map(|t| t.2).or_else(|| mouse.map(|m| plane_hit(last, self.camera.back(), self.camera.ray(rect, m))));
            if let Some(end) = end {
                preview.lines.push([last, end]);
            }
        }
        if let Some((_, _, point, _)) = target {
            preview.points.push(point);
        }
        if let (true, Some(((a, b), t, _, snapped))) = (resp.clicked_by(PointerButton::Primary), target) {
            let v = snapped.unwrap_or_else(|| self.mesh_mut().split_edge(a, b, t));
            match knife.last {
                Some(last) if last != v => match self.mesh_mut().connect_verts(last, v) {
                    Ok(_) => {
                        knife.cuts += 1;
                        self.status = format!("Knife: {} cut(s). Keep clicking, or Enter / right-click to finish.", knife.cuts);
                    }
                    Err(e) => self.status = format!("Knife: {e}. Carrying on from the new point."),
                },
                _ => {}
            }
            knife.last = Some(v);
        }
        self.knife = Some(knife);
        preview
    }

    /// The edge a loop cut should start from: the nearest edge of the face under the cursor,
    /// or failing that the nearest edge on screen.
    fn pick_edge(&self, rect: egui::Rect, pos: Pos2) -> Option<(u32, u32)> {
        let mesh = self.mesh();
        let dist = |&(a, b): &(u32, u32)| -> Option<f32> {
            let pa = self.camera.project(rect, mesh.positions[a as usize])?;
            let pb = self.camera.project(rect, mesh.positions[b as usize])?;
            Some(segment_distance(pos, pa, pb))
        };
        let nearest = |edges: Vec<(u32, u32)>, limit: f32| {
            edges.into_iter()
                .filter_map(|e| dist(&e).map(|d| (e, d)))
                .filter(|(_, d)| *d <= limit)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(e, _)| e)
        };
        let (o, d) = self.camera.ray(rect, pos);
        match mesh.raycast(o, d) {
            Some((f, _)) => {
                let v = &mesh.faces[f].verts;
                nearest((0..v.len()).map(|i| (v[i], v[(i + 1) % v.len()])).collect(), f32::MAX)
            }
            None => nearest(mesh.edges(), 14.0),
        }
    }

    fn loop_cut_step(&mut self, ui: &egui::Ui, resp: &egui::Response, rect: egui::Rect, mouse: Option<Pos2>, snap: bool, keys: bool) -> Preview {
        let Some(mut lc) = self.loop_cut.take() else { return Preview::default() };
        let key = |k: Key| keys && ui.input(|i| i.key_pressed(k));
        if key(Key::Escape) || resp.clicked_by(PointerButton::Secondary) {
            return Preview::default();
        }
        let confirm = resp.clicked_by(PointerButton::Primary);
        let enter = key(Key::Enter);
        let preview_of = |mesh: &Mesh, ring: &EdgeRing, fractions: &[f32]| {
            let mut pv = Preview::default();
            for &t in fractions {
                let pts: Vec<Vec3> = ring.edges.iter().map(|&(a, b)| mesh.positions[a as usize].lerp(mesh.positions[b as usize], t)).collect();
                pv.lines.extend(pts.windows(2).map(|w| [w[0], w[1]]));
                if ring.closed && pts.len() > 2 {
                    pv.lines.push([pts[pts.len() - 1], pts[0]]);
                }
                pv.points.extend(pts);
            }
            pv
        };

        match lc.slide.take() {
            // Phase 1: choose the ring by hovering an edge; number keys set how many cuts.
            None => {
                let digits = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
                if let Some(n) = digits.iter().position(|&k| key(k)) {
                    lc.cuts = n + 1;
                }
                let hover = mouse.filter(|m| rect.contains(*m)).and_then(|m| self.pick_edge(rect, m));
                let mut preview = Preview::default();
                if let Some((a, b)) = hover {
                    let ring = self.mesh().edge_ring(a, b);
                    let fractions: Vec<f32> = (1..=lc.cuts).map(|j| j as f32 / (lc.cuts + 1) as f32).collect();
                    preview = preview_of(self.mesh(), &ring, &fractions);
                    if confirm && lc.cuts == 1 {
                        lc.slide = Some((ring, (a, b)));
                        lc.t = 0.5;
                    } else if confirm || enter {
                        self.apply_loop_cut(&ring, &fractions);
                        return Preview::default();
                    }
                }
                self.loop_cut = Some(lc);
                preview
            }
            // Phase 2 (single cut): slide it along the chosen edge.
            Some((ring, (a, b))) => {
                let (pa, pb) = (self.mesh().positions[a as usize], self.mesh().positions[b as usize]);
                if let (Some(m), Some(sa), Some(sb)) = (mouse, self.camera.project(rect, pa), self.camera.project(rect, pb)) {
                    let mut t = ((m - sa).dot(sb - sa) / (sb - sa).length_sq().max(1e-6)).clamp(0.02, 0.98);
                    if snap {
                        // Snap the distance from the start of the edge to the grid step.
                        let len = pa.distance(pb);
                        let d = (t * len / self.grid_snap).round() * self.grid_snap;
                        if d > 1e-5 && d < len - 1e-5 {
                            t = d / len;
                        }
                    }
                    lc.t = t;
                }
                if confirm || enter {
                    self.apply_loop_cut(&ring, &[lc.t]);
                    return Preview::default();
                }
                let preview = preview_of(self.mesh(), &ring, &[lc.t]);
                lc.slide = Some((ring, (a, b)));
                self.loop_cut = Some(lc);
                preview
            }
        }
    }

    fn apply_loop_cut(&mut self, ring: &EdgeRing, fractions: &[f32]) {
        self.push_undo();
        let new = self.mesh_mut().loop_cut(ring, fractions);
        // Leave the new loop selected so it can be moved straight away.
        self.set_mode(SelMode::Vertex);
        self.sel_verts = new.into_iter().collect();
        self.status = "Loop cut added (new vertices selected).".into();
    }

    fn modal_keys(&mut self, ui: &egui::Ui) {
        let axes = self.gizmo_axes();
        let Some(m) = &mut self.modal else { return };
        let pressed = |k: Key| ui.input(|i| i.key_pressed(k));
        if !m.drag {
            let shift = ui.input(|i| i.modifiers.shift);
            for (i, (_, name, _)) in AXES.into_iter().enumerate() {
                let axis = axes[i];
                let key = [Key::X, Key::Y, Key::Z][i];
                if !pressed(key) {
                    continue;
                }
                if shift {
                    // Shift adds or removes this axis: one = along it, two = in their plane, none or all = free.
                    if m.mask == [false; 3] {
                        if let Some(k) = (0..3).find(|&k| m.axis == Some(axes[k])) {
                            m.mask[k] = true;
                        }
                    }
                    m.mask_axes = axes;
                    m.mask[i] = !m.mask[i];
                    let on: Vec<usize> = (0..3).filter(|&k| m.mask[k]).collect();
                    if on.len() == 3 {
                        m.mask = [false; 3];
                    }
                    (m.axis, m.axis_name) = match on[..] {
                        [k] => (Some(axes[k]), AXES[k].1),
                        [0, 1] => (None, "X and Y"),
                        [0, 2] => (None, "X and Z"),
                        [1, 2] => (None, "Y and Z"),
                        _ => (None, ""),
                    };
                } else {
                    // Pressing the same axis again frees the constraint.
                    m.mask = [false; 3];
                    if m.axis == Some(axis) {
                        m.axis = None;
                        m.axis_name = "";
                    } else {
                        m.axis = Some(axis);
                        m.axis_name = name;
                        m.mask[i] = true;
                    }
                }
            }
        }
        if pressed(Key::Escape) {
            self.cancel_modal();
        } else if pressed(Key::Enter) {
            self.modal = None;
        }
    }

    fn cancel_modal(&mut self) {
        if self.modal.take().is_some() {
            self.revert_last();
        }
    }

    /// Keys that only change the view: these also work while painting on the model.
    fn view_keys(&mut self, ui: &egui::Ui) -> bool {
        let pressed = |k: Key| ui.input(|i| i.key_pressed(k) && !i.modifiers.command);
        // 1 / 3 / 7 = front / right / top; with Ctrl (or Cmd) the opposite side: back / left / bottom.
        let view_key = ui.input(|i| {
            let opposite = (i.modifiers.ctrl || i.modifiers.command) as usize;
            [Key::Num1, Key::Num3, Key::Num7].iter().position(|&k| i.key_pressed(k)).map(|n| crate::app::VIEWS[n * 2 + opposite])
        });
        if let Some(view) = view_key {
            self.set_view(view.1, view.2);
        } else if pressed(Key::Num9) {
            self.flip_view();
        } else if pressed(Key::Num5) {
            self.camera.ortho = !self.camera.ortho;
            self.auto_ortho = false;
        } else if pressed(Key::Period) {
            self.frame_selected();
        } else if pressed(Key::Home) {
            self.frame_all();
        } else {
            return false;
        }
        true
    }

    fn viewport_keys(&mut self, ui: &egui::Ui) {
        if self.view_keys(ui) {
            return;
        }
        let (shift, alt) = ui.input(|i| (i.modifiers.shift, i.modifiers.alt));
        let pressed = |k: Key| ui.input(|i| i.key_pressed(k) && !i.modifiers.command);
        let ctrl = |k: Key| ui.input(|i| i.key_pressed(k) && i.modifiers.command && !i.modifiers.shift);
        if ctrl(Key::B) {
            self.start_bevel();
        } else if ctrl(Key::R) {
            self.start_loop_cut();
        } else if pressed(Key::I) {
            self.start_inset();
        } else if pressed(Key::G) {
            self.start_modal(ModalKind::Grab, None);
        } else if pressed(Key::R) {
            self.start_modal(ModalKind::Rotate, None);
        } else if pressed(Key::S) {
            self.start_modal(ModalKind::Scale, None);
        } else if pressed(Key::E) {
            self.extrude();
        } else if pressed(Key::D) && shift {
            if self.duplicate_selection() {
                self.start_modal_no_undo(ModalKind::Grab, None);
            }
        } else if pressed(Key::X) || pressed(Key::Delete) {
            self.delete_selection();
        } else if pressed(Key::A) {
            if alt { self.deselect_all() } else { self.select_all() }
        } else if pressed(Key::H) {
            if alt {
                self.show_all();
            } else if shift {
                self.isolate_selected();
            } else {
                self.hide_selected();
            }
        } else if pressed(Key::L) {
            self.select_linked();
        } else if pressed(Key::O) {
            self.set_mode(SelMode::Object);
        } else if pressed(Key::V) {
            self.set_mode(SelMode::Vertex);
        } else if pressed(Key::D) && !shift {
            self.set_mode(SelMode::Edge);
        } else if pressed(Key::M) {
            self.merge_selected_faces();
        } else if pressed(Key::F) {
            // With vertices selected that could be a face, F makes it; otherwise it is face mode.
            if self.can_make_face() {
                self.make_face();
            } else {
                self.set_mode(SelMode::Face);
            }
        } else if pressed(Key::K) {
            self.start_knife();
        } else if pressed(Key::Z) && alt {
            self.xray = !self.xray;
        } else if pressed(Key::Q) {
            self.select_tool = SelectTool::Click;
        } else if pressed(Key::B) {
            self.select_tool = SelectTool::Box;
        } else if pressed(Key::C) {
            self.select_tool = SelectTool::Circle;
        } else if pressed(Key::OpenBracket) {
            self.circle_radius = (self.circle_radius - 5.0).max(5.0);
        } else if pressed(Key::CloseBracket) {
            self.circle_radius = (self.circle_radius + 5.0).min(300.0);
        } else if pressed(Key::U) {
            self.show_uv = !self.show_uv;
        }
    }

    fn pick(&mut self, rect: egui::Rect, pos: Pos2, additive: bool) {
        let (origin, dir) = self.camera.ray(rect, pos);
        match self.sel_mode {
            SelMode::Object => {
                // Nearest visible object under the cursor becomes the active one.
                let hit = self.objects.iter().enumerate()
                    .filter(|(_, o)| o.visible)
                    .filter_map(|(i, o)| o.display_mesh().raycast(origin, dir).map(|(_, t)| (i, t)))
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                match hit {
                    Some((i, _)) => self.select_object(i, additive),
                    None if !additive => self.sel_objects.clear(),
                    None => {}
                }
            }
            SelMode::Face => {
                let hit = self.mesh().raycast(origin, dir).map(|(f, _)| f);
                if !additive {
                    self.sel_faces.clear();
                }
                if let Some(f) = hit {
                    if !self.sel_faces.remove(&f) || !additive {
                        self.sel_faces.insert(f);
                    }
                }
            }
            SelMode::Edge => {
                let hit = self.edge_near(rect, pos, 10.0);
                if !additive {
                    self.sel_edges.clear();
                }
                if let Some(e) = hit {
                    if !self.sel_edges.remove(&e) || !additive {
                        self.sel_edges.insert(e);
                    }
                }
            }
            SelMode::Vertex => {
                let mesh = self.mesh();
                let mut best: Option<(u32, f32)> = None;
                for (i, &p) in mesh.positions.iter().enumerate() {
                    let Some(sp) = self.camera.project(rect, p) else { continue };
                    let d = sp.distance(pos);
                    if d > 12.0 || best.is_some_and(|(_, bd)| bd <= d) {
                        continue;
                    }
                    if !self.point_visible(rect, p, sp, None) {
                        continue;
                    }
                    best = Some((i as u32, d));
                }
                if !additive {
                    self.sel_verts.clear();
                }
                if let Some((v, _)) = best {
                    if !self.sel_verts.remove(&v) || !additive {
                        self.sel_verts.insert(v);
                    }
                }
            }
        }
    }

    /// Is the point `p` (projected at `sp`) of the active mesh not hidden behind one of its faces?
    /// `own_face` is ignored as an occluder (used for face centres).
    fn point_visible(&self, rect: egui::Rect, p: Vec3, sp: Pos2, own_face: Option<usize>) -> bool {
        if self.xray {
            return true;
        }
        let (o, dir) = self.camera.ray(rect, sp);
        let dist = (p - o).dot(dir);
        match self.mesh().raycast(o, dir) {
            Some((f, t)) => Some(f) == own_face || t >= dist - 1e-3 * dist.max(1.0),
            None => true,
        }
    }

    fn current_sel(&self) -> Sel {
        Sel { objects: self.sel_objects.clone(), verts: self.sel_verts.clone(), edges: self.sel_edges.clone(), faces: self.sel_faces.clone() }
    }

    fn set_sel(&mut self, sel: Sel) {
        match self.sel_mode {
            SelMode::Object => {
                // Keep "active" on a selected object when possible.
                if !sel.objects.contains(&self.active) {
                    if let Some(&first) = sel.objects.iter().next() {
                        self.set_active(first);
                    }
                }
                self.sel_objects = sel.objects;
            }
            SelMode::Vertex => self.sel_verts = sel.verts,
            SelMode::Edge => self.sel_edges = sel.edges,
            SelMode::Face => self.sel_faces = sel.faces,
        }
    }

    /// Everything of the current mode's kind inside a screen region.
    /// `centre` is also ray-cast so a region lying wholly inside one big face still catches it.
    fn region_hits(&self, rect: egui::Rect, inside: impl Fn(Pos2) -> bool, centre: Pos2) -> Sel {
        let mut hits = Sel::default();
        let centre_ray = rect.contains(centre).then(|| self.camera.ray(rect, centre));
        match self.sel_mode {
            SelMode::Object => {
                for (i, obj) in self.objects.iter().enumerate() {
                    if obj.visible && obj.display_mesh().positions.iter().any(|&p| self.camera.project(rect, p).is_some_and(&inside)) {
                        hits.objects.insert(i);
                    }
                }
                if let Some((o, d)) = centre_ray {
                    let nearest = self.objects.iter().enumerate()
                        .filter(|(_, obj)| obj.visible)
                        .filter_map(|(i, obj)| obj.display_mesh().raycast(o, d).map(|(_, t)| (i, t)))
                        .min_by(|a, b| a.1.total_cmp(&b.1));
                    hits.objects.extend(nearest.map(|(i, _)| i));
                }
            }
            SelMode::Vertex => {
                for (i, &p) in self.mesh().positions.iter().enumerate() {
                    let Some(sp) = self.camera.project(rect, p) else { continue };
                    if inside(sp) && (!self.only_visible || self.point_visible(rect, p, sp, None)) {
                        hits.verts.insert(i as u32);
                    }
                }
            }
            SelMode::Edge => {
                // An edge counts when both ends, or its middle, are inside the region.
                let mesh = self.mesh();
                for (a, b) in mesh.edges() {
                    let (pa, pb) = (mesh.positions[a as usize], mesh.positions[b as usize]);
                    let mid = (pa + pb) * 0.5;
                    let (Some(sa), Some(sb), Some(sm)) = (self.camera.project(rect, pa), self.camera.project(rect, pb), self.camera.project(rect, mid)) else { continue };
                    if ((inside(sa) && inside(sb)) || inside(sm)) && (!self.only_visible || self.point_visible(rect, mid, sm, None)) {
                        hits.edges.insert(edge_key(a, b));
                    }
                }
            }
            SelMode::Face => {
                let mesh = self.mesh();
                for f in 0..mesh.faces.len() {
                    let c = mesh.face_center(f);
                    let Some(sp) = self.camera.project(rect, c) else { continue };
                    if inside(sp) && (!self.only_visible || self.point_visible(rect, c, sp, Some(f))) {
                        hits.faces.insert(f);
                    }
                }
                if let Some((o, d)) = centre_ray {
                    hits.faces.extend(mesh.raycast(o, d).map(|(f, _)| f));
                }
            }
        }
        hits
    }

    /// Nearest visible edge within `reach` screen pixels of `pos`.
    fn edge_near(&self, rect: egui::Rect, pos: Pos2, reach: f32) -> Option<Edge> {
        let mesh = self.mesh();
        let mut best: Option<(Edge, f32)> = None;
        for (a, b) in mesh.edges() {
            let (pa, pb) = (mesh.positions[a as usize], mesh.positions[b as usize]);
            let (Some(sa), Some(sb)) = (self.camera.project(rect, pa), self.camera.project(rect, pb)) else { continue };
            let d = segment_distance(pos, sa, sb);
            if d > reach || best.is_some_and(|(_, bd)| bd <= d) {
                continue;
            }
            // Judge visibility at the point of the edge nearest the cursor.
            let t = ((pos - sa).dot(sb - sa) / (sb - sa).length_sq().max(1e-6)).clamp(0.05, 0.95);
            let p = pa.lerp(pb, t);
            if self.camera.project(rect, p).is_some_and(|sp| self.point_visible(rect, p, sp, None)) {
                best = Some(((a, b), d));
            }
        }
        best.map(|(e, _)| e)
    }

    /// Alt+click / double-click: select the whole loop through the edge under the cursor.
    fn pick_loop(&mut self, rect: egui::Rect, pos: Pos2, additive: bool) {
        let Some((a, b)) = self.pick_edge(rect, pos) else { return };
        match self.sel_mode {
            SelMode::Object => {}
            SelMode::Edge => {
                let edges = self.mesh().edge_loop(a, b);
                if !additive {
                    self.sel_edges.clear();
                }
                self.sel_edges.extend(edges);
            }
            SelMode::Vertex => {
                let edges = self.mesh().edge_loop(a, b);
                if !additive {
                    self.sel_verts.clear();
                }
                self.sel_verts.extend(edges.into_iter().flat_map(|(a, b)| [a, b]));
            }
            SelMode::Face => {
                // The band of quads running across the edge nearest the cursor.
                let faces = self.mesh().edge_ring(a, b).faces();
                if !additive {
                    self.sel_faces.clear();
                }
                self.sel_faces.extend(faces);
            }
        }
    }

    /// Right-click on something that is not selected selects it first, so the menu acts on what was clicked.
    fn pick_for_menu(&mut self, rect: egui::Rect, pos: Pos2) {
        let (origin, dir) = self.camera.ray(rect, pos);
        match self.sel_mode {
            SelMode::Object => {
                let hit = self.objects.iter().enumerate()
                    .filter(|(_, o)| o.visible)
                    .filter_map(|(i, o)| o.display_mesh().raycast(origin, dir).map(|(_, t)| (i, t)))
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((i, _)) = hit {
                    if !self.sel_objects.contains(&i) {
                        self.select_object(i, false);
                    }
                }
            }
            SelMode::Face => {
                if let Some((f, _)) = self.mesh().raycast(origin, dir) {
                    if !self.sel_faces.contains(&f) {
                        self.sel_faces = [f].into();
                    }
                }
            }
            SelMode::Edge => {
                if let Some(e) = self.edge_near(rect, pos, 10.0) {
                    if !self.sel_edges.contains(&e) {
                        self.sel_edges = [e].into();
                    }
                }
            }
            SelMode::Vertex => {}
        }
    }

    /// Draw data for this frame. Whole objects come from a per-mesh cache and are
    /// grouped into two layers that are only rebuilt (and re-uploaded) when their
    /// contents change; only the object being edited is built from scratch.
    fn build_frame(&mut self, rect: egui::Rect) -> FrameData {
        let mut tris = Batch::default();
        let mut grid = Batch::default();
        let mut lines = Batch::default();
        let mut points = Batch::default();

        // The grid lies on the ground, except in the straight-on front and side views, where
        // the ground would only be a line: there it stands upright, facing the camera.
        const RED: [f32; 4] = [0.9, 0.3, 0.3, 0.7];
        const GREEN: [f32; 4] = [0.45, 0.8, 0.3, 0.7];
        const BLUE: [f32; 4] = [0.3, 0.5, 0.95, 0.7];
        let upright = match self.view_name().filter(|_| self.camera.ortho) {
            Some("Front" | "Back") => Some((Vec3::X, Vec3::Y, RED, GREEN)),
            Some("Right" | "Left") => Some((Vec3::Z, Vec3::Y, BLUE, GREEN)),
            _ => None,
        };
        let grid_behind = upright.is_some() || (self.camera.ortho && self.view_name().is_some());
        let (u, v, u_colour, v_colour) = upright.unwrap_or((Vec3::X, Vec3::Z, RED, BLUE));
        // In the upright views the grid follows what is in view, so it never runs out.
        let n = if upright.is_some() { ((self.camera.distance * 1.5).ceil() as i32).clamp(8, 60) } else { 8 };
        let centre = if upright.is_some() {
            u * self.camera.target.dot(u).round() + v * self.camera.target.dot(v).round()
        } else {
            Vec3::ZERO
        };
        let e = n as f32;
        for i in -n..=n {
            let f = i as f32;
            let c = [1.0, 1.0, 1.0, 0.09];
            grid.line(centre + u * f - v * e, centre + u * f + v * e, c);
            grid.line(centre - u * e + v * f, centre + u * e + v * f, c);
        }
        // The axes themselves, through the world origin.
        let (cu, cv) = (centre.dot(u), centre.dot(v));
        grid.line(u * (cu - e), u * (cu + e), u_colour);
        grid.line(v * (cv - e), v * (cv + e), v_colour);

        let object_mode = self.sel_mode == SelMode::Object;
        let density = self.show_density.then(|| (self.px_per_unit, self.tex_size()));
        // Which objects are drawn from the cache: everything except the one being edited.
        let edited = (!object_mode).then_some(self.active);
        let mut in_use: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut cached: Vec<(usize, u64)> = Vec::new();
        for (i, obj) in self.objects.iter().enumerate() {
            if !obj.visible || edited == Some(i) {
                continue;
            }
            let mut fp = obj.display_key();
            if let Some((ppu, tex)) = density {
                fp = mix(mix(mix(fp, 0xD15), ppu.to_bits() as u64), (tex.x as u64) << 20 | tex.y as u64);
            }
            in_use.insert(fp);
            cached.push((i, fp));
            self.geom_cache.entry(fp).or_insert_with(|| Arc::new(ObjGeom::build(&obj.display_mesh(), density)));
        }
        self.geom_cache.retain(|fp, _| in_use.contains(fp));

        // Layer 0: unselected objects, dark outlines. Layer 1: selected objects, highlighted outlines.
        let mut keys = [mix(1, 0), mix(2, self.active as u64)];
        for &(i, fp) in &cached {
            let layer = (object_mode && self.sel_objects.contains(&i)) as usize;
            keys[layer] = mix(mix(keys[layer], fp), if layer == 1 && i == self.active { 1 } else { 0 });
        }
        for layer in 0..2 {
            if self.layers[layer].key == keys[layer] {
                continue;
            }
            let (mut lt, mut ll) = (Batch::default(), Batch::default());
            for &(i, fp) in &cached {
                if (object_mode && self.sel_objects.contains(&i)) as usize != layer {
                    continue;
                }
                let geom = &self.geom_cache[&fp];
                lt.data.extend_from_slice(&geom.tris);
                let colour = match (layer, i == self.active) {
                    (0, _) => [0.04, 0.04, 0.06, 0.9],
                    (_, true) => [1.0, 0.8, 0.3, 1.0],
                    _ => ORANGE,
                };
                for [a, b] in &geom.edges {
                    ll.line(*a, *b, colour);
                }
            }
            self.layers[layer] = Layer { key: keys[layer], tris: Arc::new(lt), lines: Arc::new(ll) };
        }

        // The object being edited: per-face and per-edge highlights, rebuilt every frame.
        if let Some(obj) = edited.and_then(|i| self.objects.get(i)).filter(|o| o.visible) {
            let mesh = &obj.mesh;
            let active_verts = self.active_verts();
            let inv_view = self.camera.view().inverse();
            let (cam_right, cam_up) = (inv_view.transform_vector3(Vec3::X), inv_view.transform_vector3(Vec3::Y));
            let face_mode = self.sel_mode == SelMode::Face;
            for (fi, face) in mesh.faces.iter().enumerate() {
                let normal = mesh.face_normal(fi);
                let tint = if face_mode && self.sel_faces.contains(&fi) {
                    [1.0, 0.55, 0.1, 0.35]
                } else {
                    density.map_or([0.0; 4], |d| density_tint(mesh, fi, d))
                };
                for tri in mesh.triangulate(fi) {
                    for c in tri {
                        tris.push(mesh.positions[face.verts[c] as usize], normal, face.uvs[c], tint);
                    }
                }
            }
            for (a, b) in mesh.edges() {
                let selected = match self.sel_mode {
                    SelMode::Edge => self.sel_edges.contains(&edge_key(a, b)),
                    _ => active_verts.contains(&a) && active_verts.contains(&b),
                };
                let (pa, pb) = (mesh.positions[a as usize], mesh.positions[b as usize]);
                let c = if selected { ORANGE } else { [0.04, 0.04, 0.06, 0.9] };
                if selected {
                    // Lines are one pixel wide; redraw selected edges a pixel to each side so they stand out.
                    let px = self.camera.units_per_pixel(rect, (pa + pb) * 0.5);
                    for offset in [cam_right * px, -cam_right * px, cam_up * px, -cam_up * px] {
                        lines.line(pa + offset, pb + offset, c);
                    }
                }
                lines.line(pa, pb, c);
            }
            // The mirrored / repeated copies follow along while editing, but are not themselves editable.
            if obj.has_modifiers() {
                let full = obj.display_mesh();
                for (fi, face) in full.faces.iter().enumerate().skip(mesh.faces.len()) {
                    let normal = full.face_normal(fi);
                    for tri in full.triangulate(fi) {
                        for c in tri {
                            tris.push(full.positions[face.verts[c] as usize], normal, face.uvs[c], [0.25, 0.4, 0.7, 0.18]);
                        }
                    }
                    for k in 0..face.verts.len() {
                        let (a, b) = (face.verts[k], face.verts[(k + 1) % face.verts.len()]);
                        lines.line(full.positions[a as usize], full.positions[b as usize], [0.3, 0.5, 0.95, 0.6]);
                    }
                }
            }
            if self.sel_mode == SelMode::Vertex {
                for (i, &p) in mesh.positions.iter().enumerate() {
                    let c = if self.sel_verts.contains(&(i as u32)) { ORANGE } else { [0.0, 0.0, 0.0, 1.0] };
                    points.point(p, c);
                }
            }
        }
        if let Some(m) = &self.modal {
            if let Some(a) = m.axis {
                lines.line(m.pivot - a * 50.0, m.pivot + a * 50.0, [1.0, 1.0, 1.0, 0.5]);
            }
            for a in m.plane().into_iter().flatten() {
                lines.line(m.pivot - a * 50.0, m.pivot + a * 50.0, [1.0, 1.0, 1.0, 0.5]);
            }
        }

        FrameData {
            layers: self.layers.clone(),
            view_proj: self.camera.view_proj(rect),
            tris,
            grid,
            lines,
            points,
            texture: self.texture.as_ref().map(|t| (t.version, t.size[0], t.size[1], t.rgba.clone())),
            xray: self.xray,
            grid_behind,
        }
    }

    pub fn viewport(&mut self, ui: &mut egui::Ui) {
        let (resp, painter) = ui.allocate_painter(ui.available_size(), Sense::click_and_drag());
        let rect = resp.rect;
        self.viewport_rect = rect;
        painter.rect_filled(rect, 0.0, Color32::from_rgb(52, 55, 62));

        let (mods, scroll, pinch, mouse, press, primary_down) = ui.input(|i| {
            (i.modifiers, i.smooth_scroll_delta.y, i.zoom_delta(), i.pointer.latest_pos(), i.pointer.press_origin(), i.pointer.primary_down())
        });

        // ---- navigation (always available, also while a modal tool is running)
        if resp.hovered() {
            if scroll != 0.0 {
                self.camera.zoom((scroll * 0.004).exp());
            }
            if pinch != 1.0 {
                self.camera.zoom(pinch);
            }
        }
        let orbiting = resp.dragged_by(PointerButton::Middle)
            || resp.dragged_by(PointerButton::Secondary)
            || (resp.dragged_by(PointerButton::Primary) && mods.alt);
        if orbiting {
            let d = resp.drag_delta();
            if mods.shift {
                self.camera.pan(d.x, d.y, rect.height());
            } else {
                // Orbiting out of an axis view goes back to perspective, if the shortcut was what switched it off.
                if self.auto_ortho && d != egui::Vec2::ZERO {
                    self.camera.ortho = false;
                    self.auto_ortho = false;
                }
                self.camera.orbit(d.x, d.y);
            }
        }

        // ---- tools
        let was_busy = self.busy();
        let mut box_rect: Option<egui::Rect> = None;
        let mut preview = Preview::default();
        // Snapping is on when the toggle is set; holding Ctrl flips it for the moment.
        let snap = self.snap_on != mods.command;
        // While the UV editor is running a keyboard move / scale, keys belong to it.
        let keyboard_free = !ui.ctx().egui_wants_keyboard_input() && !self.uv.is_modal();
        // With "Paint on model" the left button paints, so there is nothing to select or drag.
        let painting = self.painting_on_model() && !was_busy;
        let mut paint_hover = None;
        // In a rig mode the mouse works on bones instead of the mesh.
        let rigging = self.rig.mode != crate::rig_ui::RigMode::Off;
        let gizmo_before = if self.show_gizmo && !self.busy() && !painting && !rigging { self.gizmo(rect) } else { None };
        let gizmo_kind = gizmo_before.as_ref().map(|g| g.kind);
        let over_gizmo = |p: Option<Pos2>| gizmo_before.as_ref().zip(p).and_then(|(g, p)| g.hit(p));

        if let Some(is_drag) = self.modal.as_ref().map(|m| m.drag) {
            if keyboard_free {
                self.modal_keys(ui);
            }
            if let Some(mouse) = mouse {
                self.update_modal(rect, mouse, snap);
            }
            if resp.clicked_by(PointerButton::Secondary) {
                self.cancel_modal();
            } else if (is_drag && !primary_down) || (!is_drag && resp.clicked_by(PointerButton::Primary)) {
                self.modal = None;
            }
            ui.ctx().request_repaint();
        } else if self.op.is_some() {
            self.op_step(ui, &resp, rect, mouse, snap, keyboard_free);
            ui.ctx().request_repaint();
        } else if self.loop_cut.is_some() {
            preview = self.loop_cut_step(ui, &resp, rect, mouse, snap, keyboard_free);
            ui.ctx().request_repaint();
        } else if self.knife.is_some() {
            preview = self.knife_step(ui, &resp, rect, mouse, keyboard_free);
            ui.ctx().request_repaint();
        } else if rigging {
            let view_key = resp.hovered() && keyboard_free && !self.rig.dragging() && self.view_keys(ui);
            self.rig_viewport(ui, &resp, rect, mouse, mods, keyboard_free && !view_key, snap);
        } else if painting {
            if resp.hovered() && keyboard_free {
                if !self.view_keys(ui) {
                    self.paint_tool_keys(ui);
                }
            }
            paint_hover = self.paint_on_model(ui, &resp, rect, mouse, mods);
        } else {
            if resp.hovered() && keyboard_free {
                self.viewport_keys(ui);
            }
            let grabbed = over_gizmo(press);
            let op = if mods.command { SelOp::Subtract } else if mods.shift { SelOp::Add } else { SelOp::Replace };
            let circle = |c: Pos2, r: f32| move |p: Pos2| p.distance(c) <= r;
            if resp.drag_started_by(PointerButton::Primary) && !mods.alt {
                if let (None, true, Some(start)) = (grabbed, self.select_tool != SelectTool::Click, press) {
                    // Begin a box or circle selection.
                    let mut base = self.current_sel();
                    if self.select_tool == SelectTool::Circle {
                        // A circle stroke paints: start from nothing unless adding / removing, then dab at the press point.
                        if op == SelOp::Replace {
                            base = Sel::default();
                        }
                        let hits = self.region_hits(rect, circle(start, self.circle_radius), start);
                        base = combine(&base, &hits, if op == SelOp::Subtract { SelOp::Subtract } else { SelOp::Add });
                        self.set_sel(base.clone());
                    }
                    self.region = Some(Region { start, op, base });
                }
                if let (Some(handle), Some(kind)) = (grabbed, gizmo_kind) {
                    // Pull a handle: a move / turn / scale that follows the drag and ends on release.
                    let axis = match handle {
                        Handle::Axis(i) => Some(i),
                        Handle::Centre => None,
                    };
                    let axes = self.gizmo_axes();
                    self.start_modal(kind, axis.map(|i| axes[i]));
                    if let Some(m) = &mut self.modal {
                        m.axis_name = axis.map_or("", |i| AXES[i].1);
                        m.start_mouse = press;
                        m.drag = true;
                        m.grabbed = Some(handle);
                    }
                }
            } else if resp.clicked_by(PointerButton::Primary) && grabbed.is_none() {
                if let Some(pos) = resp.interact_pointer_pos() {
                    if (mods.alt || resp.double_clicked()) && self.sel_mode != SelMode::Object {
                        self.pick_loop(rect, pos, mods.shift);
                    } else if self.select_tool == SelectTool::Circle {
                        // A single dab of the circle brush.
                        let base = if op == SelOp::Replace { Sel::default() } else { self.current_sel() };
                        let hits = self.region_hits(rect, circle(pos, self.circle_radius), pos);
                        self.set_sel(combine(&base, &hits, if op == SelOp::Subtract { SelOp::Subtract } else { SelOp::Add }));
                    } else {
                        self.pick(rect, pos, mods.shift || mods.command);
                    }
                }
            }

            // Continue a box / circle drag.
            if let Some(region) = self.region.take() {
                if let Some(mouse) = mouse {
                    match self.select_tool {
                        SelectTool::Box => {
                            let r = egui::Rect::from_two_pos(region.start, mouse);
                            box_rect = Some(r);
                            let hits = self.region_hits(rect, |p| r.contains(p), r.center());
                            self.set_sel(combine(&region.base, &hits, region.op));
                        }
                        SelectTool::Circle => {
                            let hits = self.region_hits(rect, circle(mouse, self.circle_radius), mouse);
                            let cur = self.current_sel();
                            self.set_sel(combine(&cur, &hits, if region.op == SelOp::Subtract { SelOp::Subtract } else { SelOp::Add }));
                        }
                        SelectTool::Click => {}
                    }
                }
                if primary_down {
                    self.region = Some(region);
                }
            }
        }

        // ---- right-click menu (not while a tool is running: there right-click cancels)
        if !was_busy && !painting && !rigging {
            if resp.secondary_clicked() {
                if let Some(pos) = resp.interact_pointer_pos() {
                    self.pick_for_menu(rect, pos);
                }
            }
            resp.context_menu(|ui| self.context_menu(ui));
        }

        // ---- draw scene
        self.draw_references(&painter, rect, false);
        if let Some(renderer) = self.renderer.clone() {
            let frame = Arc::new(self.build_frame(rect));
            painter.add(egui::PaintCallback {
                rect,
                callback: Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
                    renderer.lock().unwrap().paint(painter.gl(), &frame);
                })),
            });
        }
        self.draw_references(&painter, rect, true);

        self.rig_overlay(&painter, rect);

        // ---- draw gizmo on top (recomputed so it follows the selection while dragging)
        let dragging = self.modal.as_ref().filter(|m| m.drag).map(|m| m.grabbed.unwrap_or(Handle::Centre));
        let show = self.show_gizmo && !painting && !rigging && self.modal.as_ref().is_none_or(|m| m.drag) && self.op.is_none() && self.loop_cut.is_none() && self.knife.is_none();
        if let Some(mut g) = show.then(|| self.gizmo(rect)).flatten() {
            // While dragging, keep showing the handle type that was grabbed.
            if let Some(m) = self.modal.as_ref().filter(|m| m.drag) {
                g.kind = m.kind;
            }
            let hovered = dragging.or_else(|| resp.hover_pos().and_then(|p| g.hit(p)));
            let hot = Color32::from_rgb(255, 235, 120);
            // Far handles first so near ones overlap them.
            let back = self.camera.back();
            let mut order = [0, 1, 2];
            order.sort_by(|&a, &b| g.axes[a].dot(back).total_cmp(&g.axes[b].dot(back)));
            for i in order {
                if dragging.is_some_and(|d| d != Handle::Axis(i)) {
                    continue;
                }
                let color = if hovered == Some(Handle::Axis(i)) { hot } else { AXES[i].2 };
                if g.kind == ModalKind::Rotate {
                    // Ring: the near half solid, the far half faint.
                    for pair in g.rings[i].windows(2) {
                        let (a, b) = (pair[0], pair[1]);
                        let stroke = if a.1 && b.1 { Stroke::new(2.5, color) } else { Stroke::new(1.0, color.gamma_multiply(0.35)) };
                        painter.line_segment([a.0, b.0], stroke);
                    }
                    continue;
                }
                let Some(tip) = g.tips[i] else { continue };
                let dir = (tip - g.centre).normalized();
                let side = egui::vec2(-dir.y, dir.x);
                if g.kind == ModalKind::Scale {
                    // Scale handle: a line ending in a box.
                    painter.line_segment([g.centre, tip], Stroke::new(3.0, color));
                    painter.rect_filled(egui::Rect::from_center_size(tip, egui::Vec2::splat(11.0)), 1.0, color);
                } else {
                    let neck = tip - dir * 14.0;
                    painter.line_segment([g.centre, neck], Stroke::new(3.0, color));
                    painter.add(egui::Shape::convex_polygon(vec![tip, neck + side * 6.0, neck - side * 6.0], color, Stroke::NONE));
                }
                painter.text(tip + dir * 12.0, egui::Align2::CENTER_CENTER, AXES[i].1, egui::FontId::proportional(12.0), color);
            }
            // Centre: free move (dot) or uniform scale (box). Rotation has no centre handle.
            if dragging.is_none_or(|d| d == Handle::Centre) {
                let color = if hovered == Some(Handle::Centre) { hot } else { Color32::WHITE };
                match g.kind {
                    ModalKind::Scale => {
                        let r = egui::Rect::from_center_size(g.centre, egui::Vec2::splat(12.0));
                        painter.rect_filled(r, 1.0, Color32::from_black_alpha(120));
                        painter.rect_stroke(r, 1.0, Stroke::new(2.0, color), egui::StrokeKind::Middle);
                    }
                    ModalKind::Grab => {
                        painter.circle_filled(g.centre, 5.0, Color32::from_black_alpha(120));
                        painter.circle_stroke(g.centre, 5.0, Stroke::new(2.0, color));
                    }
                    ModalKind::Rotate => {
                        painter.circle_filled(g.centre, 2.5, Color32::WHITE);
                    }
                }
            }
        }

        // ---- origin markers: selected objects in object mode, the edited object otherwise
        let mut marked: Vec<usize> = if self.sel_mode == SelMode::Object { self.transform_objects() } else { vec![self.active] };
        if marked.len() > 12 {
            // A crowd of rings says nothing: with many objects selected only the active one is marked.
            marked.retain(|&i| i == self.active);
        }
        for i in marked {
            let Some(p) = self.objects.get(i).filter(|o| o.visible).and_then(|o| self.camera.project(rect, o.origin)) else { continue };
            let ring = if self.origin_only && self.sel_mode == SelMode::Object { 6.5 } else { 5.0 };
            painter.circle_stroke(p, ring, Stroke::new(2.5, Color32::from_black_alpha(160)));
            painter.circle_stroke(p, ring, Stroke::new(1.5, Color32::from_rgb(255, 158, 44)));
            painter.circle_filled(p, 1.5, Color32::WHITE);
        }

        // ---- selection tool overlays
        let clip = painter.with_clip_rect(rect);
        if let Some(r) = box_rect {
            clip.rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(255, 170, 60, 25));
            clip.rect_stroke(r, 0.0, Stroke::new(1.0, Color32::from_rgb(255, 190, 90)), egui::StrokeKind::Middle);
        }
        let cut_color = Color32::from_rgb(255, 230, 70);
        for [a, b] in &preview.lines {
            if let (Some(a), Some(b)) = (self.camera.project(rect, *a), self.camera.project(rect, *b)) {
                clip.line_segment([a, b], Stroke::new(2.0, cut_color));
            }
        }
        for p in &preview.points {
            if let Some(p) = self.camera.project(rect, *p) {
                clip.circle_filled(p, 3.0, cut_color);
            }
        }
        if self.select_tool == SelectTool::Circle && !self.busy() {
            if let Some(p) = resp.hover_pos() {
                clip.circle_stroke(p, self.circle_radius, Stroke::new(1.0, Color32::from_rgb(255, 190, 90)));
            }
        }

        // ---- overlay text
        let font = egui::FontId::proportional(13.0);
        let snap_note = if snap { format!("   snap {}", self.grid_snap) } else { String::new() };
        let tool_hint = if let Some(op) = &self.op {
            let what = if op.kind == OpKind::Inset {
                "Inset".to_string()
            } else {
                format!("Bevel ({} segment{}, [1-9] to change)", op.segments, if op.segments == 1 { "" } else { "s" })
            };
            if op.armed {
                Some(format!("{what}: press in the 3D view and drag to the right, release to confirm   [Esc/Right-click] cancel"))
            } else if op.drag {
                Some(format!("{what}:  {:.3}{snap_note}    drag right for more   [Ctrl] flip snap   release to confirm   [Esc] cancel", op.value))
            } else {
                Some(format!("{what}:  {:.3}{snap_note}    move the mouse right for more   [Ctrl] flip snap   [Click/Enter] confirm   [Esc/Right-click] cancel", op.value))
            }
        } else if let Some(lc) = &self.loop_cut {
            Some(if lc.slide.is_some() {
                format!("Loop cut: slide {:.0}%{snap_note}    [Click/Enter] confirm   [Ctrl] flip snap   [Esc/Right-click] cancel", lc.t * 100.0)
            } else {
                format!("Loop cut: hover an edge and click   cuts: {}   [1-9] number of cuts   [Esc/Right-click] cancel", lc.cuts)
            })
        } else if self.knife.is_some() {
            Some("Knife: click edge to edge to cut   [Ctrl] middle of edge   [Enter/Right-click] finish   [Esc] cancel".to_string())
        } else if rigging {
            self.rig_hint()
        } else {
            None
        };
        let hint = match &self.modal {
            _ if tool_hint.is_some() => tool_hint.unwrap(),
            Some(m) => {
                let what = match m.kind {
                    ModalKind::Grab => "Move",
                    ModalKind::Rotate => "Rotate",
                    ModalKind::Scale => "Scale",
                };
                let axis = if m.axis_name.is_empty() { String::new() } else { format!(" along {}", m.axis_name) };
                let snap_note = if snap { format!("   snap {}", self.grid_snap) } else { String::new() };
                if m.drag {
                    format!("{what}{axis}:  {}{snap_note}    [Ctrl] flip snap   [Esc/Right-click] cancel", m.readout)
                } else {
                    format!("{what}{axis}:  {}{snap_note}    [X/Y/Z] axis   [Shift+X/Y/Z] add or drop an axis   [Ctrl] flip snap   [Click/Enter] confirm   [Esc] cancel", m.readout)
                }
            }
            None => match self.sel_mode {
                _ if painting => "Paint on model: left button paints · right / middle button orbits · untick it in the Paint tab to select again",
                _ if self.select_tool == SelectTool::Box => "Drag a box to select · Shift add · Ctrl remove · Q back to click select",
                _ if self.select_tool == SelectTool::Circle => "Paint with the circle to select · Shift add · Ctrl remove · [ ] radius · Q back to click select",
                SelMode::Object if self.origin_only => "Origin mode: drag an arrow or press G to move only the origin (orange ring) · click the Origin tile to leave",
                SelMode::Object => "Click an object to select · Shift+click add · Drag a handle to move, turn or scale · G/R/S · Tab to edit faces",
                _ => "Click select · Shift adds · Alt/double-click loop · Right-click menu · G/R/S transform · Tab back to objects",
            }.to_string(),
        };
        painter.text(rect.left_bottom() + egui::vec2(8.0, -8.0), egui::Align2::LEFT_BOTTOM, hint, font.clone(), Color32::from_gray(200));
        let mode = match self.sel_mode {
            _ if self.rig.mode == crate::rig_ui::RigMode::Bones => "Bones",
            _ if self.rig.mode == crate::rig_ui::RigMode::Weights => "Weights",
            _ if self.rig.mode == crate::rig_ui::RigMode::Pose => "Pose mode",
            SelMode::Object => "Object mode",
            SelMode::Vertex => "Vertex mode",
            SelMode::Edge => "Edge mode",
            SelMode::Face => "Face mode",
        };
        let name = self.objects.get(self.active).map_or("no object", |o| o.name.as_str());
        let proj = match (self.view_name(), self.camera.ortho) {
            (Some(view), true) => format!("{view} · Ortho"),
            (Some(view), false) => format!("{view} · Perspective"),
            (None, true) => "Ortho".to_string(),
            (None, false) => "Perspective".to_string(),
        };

        let name = if self.sel_mode == SelMode::Object && self.sel_objects.len() != 1 {
            format!("{} objects selected", self.sel_objects.len())
        } else {
            name.to_string()
        };
        let tool = match self.select_tool {
            SelectTool::Click => "",
            SelectTool::Box => " · Box select",
            SelectTool::Circle => " · Circle select",
        };
        let mut snap_txt = if self.snap_on { format!(" · Snap {}", self.grid_snap) } else { String::new() };
        if self.gizmo_local {
            snap_txt += " · Local axes";
        }
        // Less permanent states go on a second line, clear of the view buttons.
        let mut notes: Vec<String> = Vec::new();
        if painting {
            notes.push(match paint_hover {
                Some((x, y)) => format!("Paint on model · pixel {x}, {y}"),
                None => "Paint on model".to_string(),
            });
        }
        if self.show_density {
            notes.push("Density check: blue = too few pixels, red = too many".to_string());
        }
        let hidden = self.objects.iter().filter(|o| !o.visible).count();
        if hidden > 0 {
            notes.push(format!("{hidden} hidden (Alt+H shows all)"));
        }
        if !notes.is_empty() {
            painter.text(rect.left_top() + egui::vec2(8.0, 26.0), egui::Align2::LEFT_TOP, notes.join(" · "), font.clone(), Color32::from_rgb(255, 200, 130));
        }
        painter.text(rect.left_top() + egui::vec2(8.0, 8.0), egui::Align2::LEFT_TOP, format!("{mode} · {name} · {proj}{tool}{snap_txt}"), font, Color32::from_gray(200));

        // ---- view buttons, top right
        let current = self.view_name();
        let bar = egui::Rect::from_min_max(egui::pos2(rect.right() - 430.0, rect.top() + 6.0), egui::pos2(rect.right() - 6.0, rect.top() + 28.0));
        let mut chosen = None;
        let mut toggle_ortho = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(bar).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.add_enabled_ui(!was_busy, |ui| {
                if ui.selectable_label(self.xray, "X-ray").on_hover_text("See through the mesh  ·  Alt+Z").clicked() {
                    self.xray = !self.xray;
                }
                toggle_ortho = ui.selectable_label(self.camera.ortho, "Ortho").on_hover_text("Orthographic (no perspective)  ·  5").clicked();
                ui.add_space(6.0);
                for (view, tip) in crate::app::VIEWS.iter().zip(["1", "Ctrl+1", "3", "Ctrl+3", "7", "Ctrl+7"]).rev() {
                    if ui.selectable_label(current == Some(view.0), view.0).on_hover_text(format!("{} view  ·  {tip}", view.0)).clicked() {
                        chosen = Some(*view);
                    }
                }
            });
        });
        if let Some(view) = chosen {
            self.set_view(view.1, view.2);
        }
        if toggle_ortho {
            self.camera.ortho = !self.camera.ortho;
            self.auto_ortho = false;
        }
    }
}

impl Gizmo {
    /// Which handle is under the screen position.
    fn hit(&self, p: Pos2) -> Option<Handle> {
        if self.kind != ModalKind::Rotate && p.distance(self.centre) <= 8.0 {
            return Some(Handle::Centre);
        }
        let mut best: Option<(usize, f32)> = None;
        let mut consider = |i: usize, d: f32, reach: f32| {
            if d <= reach && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((i, d));
            }
        };
        for i in 0..3 {
            if self.kind == ModalKind::Rotate {
                // Only the near half of each ring can be grabbed.
                for pair in self.rings[i].windows(2) {
                    if pair[0].1 && pair[1].1 {
                        consider(i, segment_distance(p, pair[0].0, pair[1].0), 7.0);
                    }
                }
            } else if let Some(tip) = self.tips[i] {
                consider(i, segment_distance(p, self.centre, tip), 9.0);
            }
        }
        best.map(|(i, _)| Handle::Axis(i))
    }
}

fn segment_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(1e-6)).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

/// Parameter along the line `p + t*a` closest to a ray.
pub(crate) fn line_param(p: Vec3, a: Vec3, (o, d): (Vec3, Vec3)) -> f32 {
    let w = p - o;
    let (aa, ad, dd, aw, dw) = (a.dot(a), a.dot(d), d.dot(d), a.dot(w), d.dot(w));
    let denom = aa * dd - ad * ad;
    if denom.abs() < 1e-6 {
        return 0.0;
    }
    (ad * dw - dd * aw) / denom
}

/// Intersection of a ray with the plane through `p` with normal `n`.
pub(crate) fn plane_hit(p: Vec3, n: Vec3, (o, d): (Vec3, Vec3)) -> Vec3 {
    let denom = d.dot(n);
    if denom.abs() < 1e-6 {
        return p;
    }
    o + d * ((p - o).dot(n) / denom)
}
