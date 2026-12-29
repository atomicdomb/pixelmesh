//! Application state, menus, tool panel and file handling.

use crate::camera::Camera;
use crate::render::Renderer;
use crate::uv_editor::UvEditor;
use crate::viewport::Modal;
use eframe::egui::{self, Key};
use glam::{Vec2, Vec3};
use pixelmesh::mesh::Mesh;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelMode {
    /// Whole objects: click picks an object, transforms move all of it.
    Object,
    Vertex,
    Edge,
    Face,
}

/// An edge as its two vertex indices, smaller first.
pub type Edge = (u32, u32);

pub fn edge_key(a: u32, b: u32) -> Edge {
    (a.min(b), a.max(b))
}

/// How left-click / left-drag selects in the viewport.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectTool {
    Click,
    /// Drag a rectangle.
    Box,
    /// Paint with a circle around the cursor.
    Circle,
}

/// One named mesh in the scene. Transforms are baked straight into the vertices.
#[derive(Clone, Serialize, Deserialize)]
pub struct Object {
    pub name: String,
    pub mesh: Mesh,
    #[serde(default = "yes")]
    pub visible: bool,
    /// The object's pivot (world space). Object-mode rotation and scaling turn about it,
    /// and it becomes the model's position in exported FBX files.
    #[serde(default)]
    pub origin: Vec3,
    /// Orientation as XYZ Euler angles in degrees. The vertices are stored already
    /// rotated; this records by how much, so it can be shown, edited and exported.
    #[serde(default)]
    pub rotation: Vec3,
    /// Mirror modifier: reflect the mesh across the plane through the origin facing
    /// the object's own X / Y / Z axis. Shown and exported, but not part of `mesh`.
    #[serde(default)]
    pub mirror: [bool; 3],
    /// Array modifier: repeat the mesh this many times in a row (1 = off)...
    #[serde(default = "one")]
    pub array_count: u32,
    /// ...each copy this far from the last, along the object's own axes.
    #[serde(default = "unit_x")]
    pub array_offset: Vec3,
    /// Turn per copy, in degrees about the object's own axes.
    #[serde(default)]
    pub array_rotation: Vec3,
    /// Size factor per copy.
    #[serde(default = "ones")]
    pub array_scale: Vec3,
    /// Place each copy from the one before it instead of from the original.
    #[serde(default)]
    pub array_relative: bool,
    /// Skeleton, skin weights and animation clips.
    #[serde(default)]
    pub rig: pixelmesh::rig::Rig,
    /// The pose the skeleton is shown in right now (empty = at rest). Not saved: it comes from the clips.
    #[serde(skip)]
    pub pose: Vec<pixelmesh::rig::Pose>,
}

fn ones() -> Vec3 {
    Vec3::ONE
}

fn one() -> u32 {
    1
}

fn unit_x() -> Vec3 {
    Vec3::X
}

impl Object {
    pub fn new(name: impl Into<String>, mesh: Mesh) -> Self {
        Object { name: name.into(), mesh, visible: true, origin: Vec3::ZERO, rotation: Vec3::ZERO, mirror: [false; 3], array_count: 1, array_offset: Vec3::X, array_rotation: Vec3::ZERO, array_scale: Vec3::ONE, array_relative: false, rig: Default::default(), pose: Vec::new() }
    }

    pub fn has_mirror(&self) -> bool {
        self.mirror.iter().any(|m| *m)
    }

    pub fn has_array(&self) -> bool {
        self.array_count > 1
    }

    /// True when a modifier makes the object look different from its own mesh.
    pub fn has_modifiers(&self) -> bool {
        self.has_mirror() || self.has_array()
    }

    /// The mesh as it is shown and exported: with the mirror and array modifiers applied.
    /// The object's own faces always come first, in their own order.
    pub fn display_mesh(&self) -> std::borrow::Cow<'_, Mesh> {
        let posed = self.is_posed();
        if !self.has_modifiers() && !posed {
            return std::borrow::Cow::Borrowed(&self.mesh);
        }
        let (mut mesh, weights) = self.modified();
        if posed {
            // The mirrored and repeated copies are skinned too, each following its own bones.
            mesh.positions = pixelmesh::rig::skin_points(&mesh.positions, &weights, &self.rig.skin_matrices(&self.pose));
        }
        std::borrow::Cow::Owned(mesh)
    }

    /// The plane left and right are measured from: through the origin, facing the object's own X axis.
    /// The Mirror X modifier, "Mirror bones" and "Paste mirrored" all use it.
    pub fn mirror_plane(&self) -> pixelmesh::rig::Mirror {
        pixelmesh::rig::Mirror::new(self.origin, pixelmesh::xform::euler_quat(self.rotation) * Vec3::X)
    }

    /// The mesh at rest with the mirror and array modifiers applied, and the skin weights of
    /// every vertex of it. A vertex made by Mirror X follows the bones of the other side
    /// ("Arm.L" becomes "Arm.R", when there is such a bone); every other copy follows the
    /// same bones as the vertex it was copied from.
    pub fn modified(&self) -> (Mesh, Vec<pixelmesh::rig::Influences>) {
        let rigged = !self.rig.is_empty();
        let mut weights = if rigged { self.rig.weights.clone() } else { Vec::new() };
        if rigged {
            weights.resize(self.mesh.positions.len(), Vec::new());
        }
        let q = pixelmesh::xform::euler_quat(self.rotation);
        let mut mesh = self.mesh.clone();
        for (i, (axis, on)) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter().zip(self.mirror).enumerate() {
            if on {
                let (mirrored, sources) = mesh.mirrored_map(self.origin, q * axis, 1e-4);
                if rigged {
                    let own = mesh.positions.len();
                    weights = sources.iter().enumerate().map(|(v, &s)| {
                        let w = &weights[s as usize];
                        if v >= own && i == 0 { self.rig.swap_sides(w) } else { w.clone() }
                    }).collect();
                }
                mesh = mirrored;
            }
        }
        if self.has_array() {
            let unit = mesh.clone();
            let unit_weights = weights.clone();
            let step = self.array_step();
            let inverse = q.inverse();
            for i in 1..self.array_count.min(512) {
                // Placed in the object's own axes, about its origin.
                let place = pixelmesh::xform::array_copy(&step, i);
                let mut copy = unit.clone();
                for p in &mut copy.positions {
                    *p = self.origin + q * place.transform_point3(inverse * (*p - self.origin));
                }
                mesh.append(&copy);
                weights.extend(unit_weights.iter().cloned());
            }
        }
        (mesh, weights)
    }

    /// True when the skeleton is in a pose that moves the mesh away from its rest shape.
    pub fn is_posed(&self) -> bool {
        !self.rig.is_empty() && self.pose.iter().any(|p| !p.is_rest())
    }

    pub fn array_step(&self) -> pixelmesh::xform::ArrayStep {
        pixelmesh::xform::ArrayStep {
            offset: self.array_offset,
            rotation: self.array_rotation,
            // A zero or negative size would collapse the copies or turn them inside out.
            scale: self.array_scale.max(Vec3::splat(0.01)),
            relative: self.array_relative,
        }
    }

    /// Changes whenever `display_mesh` would.
    pub fn display_key(&self) -> u64 {
        use pixelmesh::mesh::mix;
        let mut fp = self.mesh.fingerprint();
        if self.is_posed() {
            let bits = |v: f32| v.to_bits() as u64;
            fp = self.pose.iter().fold(mix(fp, 0x9053), |h, p| {
                [p.pos.x, p.pos.y, p.pos.z, p.rot.x, p.rot.y, p.rot.z, p.rot.w, p.scale.x, p.scale.y, p.scale.z].iter().fold(h, |h, &c| mix(h, bits(c)))
            });
            // The weights and bone positions shape the result too.
            fp = self.rig.bones.iter().fold(fp, |h, b| b.head.to_array().iter().fold(h, |h, &c| mix(h, bits(c))));
            fp = mix(fp, self.rig.weights.iter().map(|w| w.iter().map(|x| x.0 as u64 * 31 + bits(x.1)).sum::<u64>()).fold(0u64, |h, x| h.wrapping_mul(1_000_003).wrapping_add(x)));
        }
        if !self.has_modifiers() {
            return fp;
        }
        let bits = self.mirror.iter().enumerate().fold(0u64, |b, (i, on)| b | (*on as u64) << i) | (self.array_count as u64) << 8 | (self.array_relative as u64) << 40;
        [self.origin, self.rotation, self.array_offset, self.array_rotation, self.array_scale].iter().flat_map(|v| v.to_array()).fold(mix(fp, bits + 1), |h, c| mix(h, c.to_bits() as u64))
    }

    pub fn bounds(&self) -> Option<(Vec3, Vec3)> {
        let first = *self.mesh.positions.first()?;
        Some(self.mesh.positions.iter().fold((first, first), |(lo, hi), p| (lo.min(*p), hi.max(*p))))
    }
}

/// Where "set origin" puts an object's pivot.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OriginTo {
    Centre,
    Base,
    World,
    Selection,
}

fn yes() -> bool {
    true
}

pub struct Snapshot {
    objects: Vec<Object>,
    active: usize,
    sel_objects: BTreeSet<usize>,
    sel_edges: BTreeSet<Edge>,
    sel_verts: BTreeSet<u32>,
    sel_faces: BTreeSet<usize>,
}

/// What the left panel shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LeftTab {
    Uv,
    Paint,
}

/// One step on the undo stack: either the scene or the texture's pixels as they were.
enum UndoStep {
    Scene(Snapshot),
    Pixels { rgba: Arc<Vec<u8>>, size: [u32; 2] },
}

pub struct Texture {
    pub path: PathBuf,
    pub size: [u32; 2],
    pub rgba: Arc<Vec<u8>>,
    pub file_bytes: Vec<u8>,
    pub handle: egui::TextureHandle,
    pub version: u64,
    pub mtime: Option<SystemTime>,
    /// Painted on since it was last loaded or saved.
    pub dirty: bool,
    /// False for a new canvas that has never been saved.
    pub on_disk: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ProjectFile {
    pub version: u32,
    #[serde(default)]
    pub objects: Vec<Object>,
    /// Version 1 files stored a single mesh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh: Option<Mesh>,
    pub texture: Option<String>,
    pub px_per_unit: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<crate::scene::RefSave>,
    /// Only in recovery files: the project file this work belongs to, and where its texture really lives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_texture: Option<String>,
}

pub struct App {
    pub objects: Vec<Object>,
    /// Index of the object being edited / moved.
    pub active: usize,
    /// Objects selected in object mode (moved, deleted, duplicated or merged together).
    pub sel_objects: BTreeSet<usize>,
    pub select_tool: SelectTool,
    /// Radius of the circle-select brush in screen pixels.
    pub circle_radius: f32,
    /// Box / circle select skip vertices and faces hidden behind geometry.
    pub only_visible: bool,
    pub region: Option<crate::viewport::Region>,
    /// Inset / bevel being sized with the mouse.
    pub op: Option<crate::viewport::OpModal>,
    /// Loop cut being placed.
    pub loop_cut: Option<crate::viewport::LoopCut>,
    pub empty: Mesh,
    pub sel_mode: SelMode,
    last_edit_mode: SelMode,
    pub sel_verts: BTreeSet<u32>,
    pub sel_edges: BTreeSet<Edge>,
    pub sel_faces: BTreeSet<usize>,
    undo: Vec<UndoStep>,
    redo: Vec<UndoStep>,
    /// Counts every change to the scene; compared against the counts at the last save / autosave.
    pub edits: u64,
    pub saved_edits: u64,
    pub left_tab: LeftTab,
    pub paint: crate::paint::Paint,
    /// Draw data per distinct mesh, and the two cached layers built from it (see `build_frame`).
    pub geom_cache: std::collections::HashMap<u64, Arc<crate::viewport::ObjGeom>>,
    pub layers: [crate::render::Layer; crate::render::LAYERS],
    /// Prefix groups currently unfolded in the object list.
    pub expanded_groups: BTreeSet<String>,
    /// Interface icons, uploaded once at start-up.
    pub icons: std::collections::HashMap<pixelmesh::icons::Icon, egui::TextureHandle>,

    pub camera: Camera,
    pub renderer: Option<Arc<Mutex<Renderer>>>,
    pub modal: Option<Modal>,
    pub viewport_rect: egui::Rect,
    pub uv: UvEditor,

    pub texture: Option<Texture>,
    tex_counter: u64,
    last_mtime_check: f64,

    /// Object mode: moving affects only the origin, not the geometry.
    pub origin_only: bool,
    /// The view was switched to orthographic by a view shortcut; orbiting switches it back.
    pub auto_ortho: bool,
    /// Which handles the 3D view shows on the selection: move arrows, rotation rings or scale boxes.
    pub gizmo_kind: crate::viewport::ModalKind,
    pub snap_on: bool,
    pub grid_snap: f32,
    pub show_uv: bool,
    pub show_gizmo: bool,
    pub px_per_unit: f32,
    /// Unwrap: edges sharper than this many degrees become seams.
    pub seam_angle: f32,
    /// Unwrap: empty pixels between islands.
    pub uv_padding: u32,
    pub segments: u32,
    pub embed_texture: bool,
    pub project_path: Option<PathBuf>,
    pub status: String,

    /// Handles follow the object's own axes instead of the world's.
    pub gizmo_local: bool,
    /// Tint faces in the 3D view by how far their texel density is from "pixels per unit".
    pub show_density: bool,
    /// UVs copied from faces (one list of corners per face).
    pub uv_clipboard: Vec<Vec<Vec2>>,
    /// Export only the selected objects.
    pub export_selected: bool,
    pub settings: crate::scene::Settings,
    pub autosave: crate::scene::Autosave,
    /// Reference images for the front, side and top views.
    pub refs: [Option<crate::scene::RefImage>; 3],
    pub ref_slot: usize,
    /// "Quit with unsaved changes?" is showing.
    pub confirm_quit: bool,
    /// Segments used by the last bevel; the next one starts with the same.
    pub bevel_segments: u32,
    /// Text to put on the system clipboard at the next opportunity (see `copy_uvs`).
    pub clipboard_marker: Option<&'static str>,
    /// See-through faces in the 3D view; edges and vertices behind them show and can be picked.
    pub xray: bool,
    pub knife: Option<crate::viewport::Knife>,
    /// Rigging and animation state.
    pub rig: crate::rig_ui::RigUi,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, args: &[String]) -> Self {
        let renderer = match cc.gl.as_ref().map(|gl| Renderer::new(gl)) {
            Some(Ok(r)) => Some(Arc::new(Mutex::new(r))),
            Some(Err(e)) => {
                eprintln!("renderer init failed: {e}");
                None
            }
            None => None,
        };
        crate::sidebar::apply_theme(&cc.egui_ctx);
        let mut app = App {
            objects: vec![Object::new("Cube", Mesh::cube())],
            active: 0,
            sel_objects: [0].into(),
            select_tool: SelectTool::Click,
            circle_radius: 40.0,
            only_visible: true,
            region: None,
            op: None,
            loop_cut: None,
            empty: Mesh::default(),
            sel_mode: SelMode::Object,
            last_edit_mode: SelMode::Face,
            sel_verts: BTreeSet::new(),
            sel_edges: BTreeSet::new(),
            sel_faces: BTreeSet::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            left_tab: LeftTab::Uv,
            paint: crate::paint::Paint::default(),
            geom_cache: std::collections::HashMap::new(),
            layers: Default::default(),
            expanded_groups: BTreeSet::new(),
            icons: {
                // Icons come from assets/icons.png (compiled into the program); anything
                // that image does not contain falls back to the built-in drawing.
                let atlas = image::load_from_memory(include_bytes!("../assets/icons.png")).ok().map(|i| i.to_rgba8());
                pixelmesh::icons::ALL.iter().map(|&icon| {
                    let size = pixelmesh::icons::SIZE as usize;
                    let px = atlas.as_ref()
                        .and_then(|a| pixelmesh::icons::from_atlas(a.as_raw(), a.width(), a.height(), icon))
                        // An empty cell means the image predates this icon: use the built-in drawing.
                        .filter(|px| px.chunks_exact(4).any(|p| p[3] != 0))
                        .unwrap_or_else(|| pixelmesh::icons::pixels(icon));
                    let img = egui::ColorImage::from_rgba_unmultiplied([size, size], &px);
                    (icon, cc.egui_ctx.load_texture(format!("icon-{icon:?}"), img, egui::TextureOptions::NEAREST))
                }).collect()
            },
            camera: Camera::default(),
            renderer,
            modal: None,
            viewport_rect: egui::Rect::NOTHING,
            uv: UvEditor::default(),
            texture: None,
            tex_counter: 0,
            last_mtime_check: 0.0,
            origin_only: false,
            auto_ortho: false,
            gizmo_kind: crate::viewport::ModalKind::Grab,
            snap_on: false,
            grid_snap: 0.25,
            show_uv: true,
            show_gizmo: true,
            px_per_unit: 16.0,
            seam_angle: 50.0,
            uv_padding: 1,
            segments: 8,
            embed_texture: false,
            project_path: None,
            status: "Welcome. Add meshes, drag the arrows to move them, press Tab to edit faces.".into(),
            edits: 0,
            saved_edits: 0,
            gizmo_local: false,
            show_density: false,
            uv_clipboard: Vec::new(),
            export_selected: false,
            settings: crate::scene::Settings::load(),
            autosave: crate::scene::Autosave::default(),
            refs: [None, None, None],
            ref_slot: 0,
            confirm_quit: false,
            bevel_segments: 1,
            clipboard_marker: None,
            xray: false,
            knife: None,
            rig: Default::default(),
        };
        app.load_saved_palette();
        app.autosave.find_recovery();
        // `--export file.fbx` / `--export-groups folder`: convert the files given and exit, without opening a window for long.
        let option = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
        let (export, export_groups) = (option("--export"), option("--export-groups"));
        let skip: Vec<&String> = [&export, &export_groups].into_iter().flatten().collect();
        for a in args.iter().filter(|a| !a.starts_with("--") && !skip.contains(a)) {
            app.open_path(&cc.egui_ctx, Path::new(a));
        }
        if export.is_some() || export_groups.is_some() {
            if let Some(path) = export {
                app.export_fbx(Path::new(&path));
                println!("{}", app.status);
            }
            if let Some(dir) = export_groups {
                app.export_groups(Path::new(&dir));
                println!("{}", app.status);
            }
            std::process::exit(0);
        }
        app
    }

    /// Open a file given on the command line or handed over by the system, by its type.
    pub fn open_path(&mut self, ctx: &egui::Context, p: &Path) {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "bmp" | "tga" => self.load_texture(ctx, p),
            "fbx" => {
                // Opening an FBX into the untouched start-up scene: show just that file.
                if self.undo.is_empty() && self.project_path.is_none() {
                    self.objects.clear();
                    self.sel_objects.clear();
                }
                self.import_fbx(ctx, p);
            }
            "pmesh" => self.open_project(ctx, p),
            _ => self.status = format!("PixelMesh cannot open {}", p.display()),
        }
        // Come to the front when a file arrives while the window is in the background.
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    // --------------------------------------------------------------- objects

    /// True while a tool that follows the mouse is running; menus and panels are locked meanwhile.
    pub fn busy(&self) -> bool {
        self.modal.is_some() || self.op.is_some() || self.loop_cut.is_some() || self.knife.is_some() || self.rig.dragging()
    }

    /// Mesh of the active object (an empty mesh when the scene has no objects).
    pub fn mesh(&self) -> &Mesh {
        self.objects.get(self.active).map_or(&self.empty, |o| &o.mesh)
    }

    pub fn mesh_mut(&mut self) -> &mut Mesh {
        if self.active < self.objects.len() {
            &mut self.objects[self.active].mesh
        } else {
            self.empty = Mesh::default();
            &mut self.empty
        }
    }

    pub fn set_active(&mut self, index: usize) {
        if index != self.active && index < self.objects.len() {
            self.active = index;
            self.clear_selection();
        }
    }

    /// Select an object. With `toggle` (Shift/Ctrl+click) it is added to or removed from the selection.
    pub fn select_object(&mut self, index: usize, toggle: bool) {
        if !toggle {
            self.sel_objects = [index].into();
            self.set_active(index);
        } else if self.sel_objects.remove(&index) {
            // Deselected the active one: hand "active" to another selected object.
            if index == self.active {
                if let Some(&other) = self.sel_objects.iter().next() {
                    self.set_active(other);
                }
            }
        } else {
            self.sel_objects.insert(index);
            self.set_active(index);
        }
    }

    /// (object, vertex) pairs the transform tools act on.
    pub fn transform_targets(&self) -> Vec<(usize, u32)> {
        match self.sel_mode {
            SelMode::Object if self.origin_only => Vec::new(),
            SelMode::Object => self.sel_objects.iter()
                .filter(|&&i| self.objects.get(i).is_some_and(|o| o.visible))
                .flat_map(|&i| (0..self.objects[i].mesh.positions.len() as u32).map(move |v| (i, v)))
                .collect(),
            _ => self.active_verts().into_iter().map(|v| (self.active, v)).collect(),
        }
    }

    /// Selected, visible objects (object mode only): the ones whose origin follows a transform.
    pub fn transform_objects(&self) -> Vec<usize> {
        if self.sel_mode != SelMode::Object {
            return Vec::new();
        }
        self.sel_objects.iter().copied().filter(|&i| self.objects.get(i).is_some_and(|o| o.visible)).collect()
    }

    /// Move the origin of the selected objects (object mode) or the edited object without touching the geometry.
    pub fn set_origin(&mut self, to: OriginTo) {
        let targets: Vec<usize> = if self.sel_mode == SelMode::Object {
            self.sel_objects.iter().copied().collect()
        } else if self.active < self.objects.len() {
            vec![self.active]
        } else {
            Vec::new()
        };
        let selection = self.active_verts();
        let mut moves = Vec::new();
        for i in targets {
            let obj = &self.objects[i];
            let target = match to {
                OriginTo::World => Some(Vec3::ZERO),
                OriginTo::Centre => obj.bounds().map(|(lo, hi)| (lo + hi) * 0.5),
                OriginTo::Base => obj.bounds().map(|(lo, hi)| Vec3::new((lo.x + hi.x) * 0.5, lo.y, (lo.z + hi.z) * 0.5)),
                OriginTo::Selection if i == self.active && !selection.is_empty() => {
                    Some(selection.iter().map(|&v| obj.mesh.positions[v as usize]).sum::<Vec3>() / selection.len() as f32)
                }
                OriginTo::Selection => None,
            };
            moves.extend(target.map(|t| (i, t)));
        }
        if moves.is_empty() {
            self.status = "Nothing to set the origin from.".into();
            return;
        }
        self.push_undo();
        for (i, t) in moves {
            self.objects[i].origin = t;
        }
        self.status = "Origin moved (geometry unchanged).".into();
    }

    /// Make the active object's mirror permanent: the mirrored half becomes real, editable geometry.
    pub fn apply_mirror(&mut self) {
        let Some(obj) = self.objects.get(self.active).filter(|o| o.has_modifiers()) else {
            self.status = "This object has no mirror or array to apply.".into();
            return;
        };
        // Baked at rest, with the weights of the copies, so a rigged object stays rigged.
        let (baked, weights) = obj.modified();
        self.push_undo();
        let obj = &mut self.objects[self.active];
        obj.mesh = baked;
        if !obj.rig.is_empty() {
            obj.rig.weights = weights;
        }
        obj.mirror = [false; 3];
        obj.array_count = 1;
        self.clear_selection();
        self.status = "Applied: the mirrored / repeated copies are now ordinary geometry.".into();
    }

    /// Join every selected object into the active one.
    pub fn merge_selected(&mut self) {
        if self.sel_mode != SelMode::Object || self.sel_objects.len() < 2 {
            self.status = "Merge needs two or more objects selected in object mode (Shift+click to add).".into();
            return;
        }
        let target = if self.sel_objects.contains(&self.active) { self.active } else { *self.sel_objects.iter().next().unwrap() };
        self.push_undo();
        let others: Vec<usize> = self.sel_objects.iter().copied().filter(|&i| i != target).collect();
        // Mirror modifiers are baked first: each object goes in the way it looks.
        let baked = self.objects[target].display_mesh().into_owned();
        self.objects[target].mesh = baked;
        self.objects[target].mirror = [false; 3];
        self.objects[target].array_count = 1;
        for &i in &others {
            let mesh = self.objects[i].display_mesh().into_owned();
            self.objects[target].mesh.append(&mesh);
        }
        for &i in others.iter().rev() {
            self.objects.remove(i);
        }
        let target = target - others.iter().filter(|&&i| i < target).count();
        self.active = target;
        self.sel_objects = [target].into();
        self.clear_selection();
        self.status = format!("Merged {} objects into \"{}\"", others.len() + 1, self.objects[target].name);
    }

    pub fn unique_name(&self, base: &str) -> String {
        let taken = |n: &str| self.objects.iter().any(|o| o.name == n);
        if !taken(base) {
            return base.to_string();
        }
        (1..).map(|i| format!("{base}.{i:03}")).find(|n| !taken(n)).unwrap()
    }

    // ------------------------------------------------------------ selection

    /// Vertices the transform tools act on.
    pub fn active_verts(&self) -> BTreeSet<u32> {
        match self.sel_mode {
            SelMode::Object => (0..self.mesh().positions.len() as u32).collect(),
            SelMode::Vertex => self.sel_verts.clone(),
            SelMode::Edge => self.sel_edges.iter().flat_map(|&(a, b)| [a, b]).collect(),
            SelMode::Face => self.mesh().verts_of_faces(&self.sel_faces),
        }
    }

    fn face_edges(&self, f: usize) -> Vec<Edge> {
        let v = &self.mesh().faces[f].verts;
        (0..v.len()).map(|i| edge_key(v[i], v[(i + 1) % v.len()])).collect()
    }

    /// Faces the face / UV tools act on. In vertex mode: faces whose corners are all
    /// selected; in edge mode: faces whose edges are all selected.
    pub fn active_faces(&self) -> BTreeSet<usize> {
        let count = self.mesh().faces.len();
        match self.sel_mode {
            SelMode::Object => (0..count).collect(),
            SelMode::Face => self.sel_faces.clone(),
            SelMode::Vertex => (0..count)
                .filter(|&f| self.mesh().faces[f].verts.iter().all(|v| self.sel_verts.contains(v)))
                .collect(),
            SelMode::Edge => (0..count)
                .filter(|&f| self.face_edges(f).iter().all(|e| self.sel_edges.contains(e)))
                .collect(),
        }
    }

    /// Select these faces in whatever edit mode is current (their vertices / edges in those modes).
    pub fn select_faces(&mut self, faces: BTreeSet<usize>) {
        self.sel_verts = self.mesh().verts_of_faces(&faces);
        self.sel_edges = faces.iter().flat_map(|&f| self.face_edges(f)).collect();
        self.sel_faces = faces;
    }

    pub fn set_mode(&mut self, mode: SelMode) {
        // Carry the selection over so switching between edit modes does not lose it.
        match (self.sel_mode, mode) {
            (SelMode::Face, SelMode::Vertex) => self.sel_verts = self.mesh().verts_of_faces(&self.sel_faces),
            (SelMode::Face, SelMode::Edge) => self.sel_edges = self.sel_faces.iter().flat_map(|&f| self.face_edges(f)).collect(),
            (SelMode::Edge, SelMode::Vertex) => self.sel_verts = self.active_verts(),
            (SelMode::Vertex, SelMode::Edge) => {
                self.sel_edges = self.mesh().edges().into_iter().filter(|(a, b)| self.sel_verts.contains(a) && self.sel_verts.contains(b)).collect()
            }
            (SelMode::Vertex | SelMode::Edge, SelMode::Face) => self.sel_faces = self.active_faces(),
            _ => {}
        }
        if mode != SelMode::Object {
            self.last_edit_mode = mode;
        } else if self.sel_objects.is_empty() && self.active < self.objects.len() {
            // Coming back from editing: the edited object is the selected one.
            self.sel_objects.insert(self.active);
        }
        self.region = None;
        self.sel_mode = mode;
    }

    /// Tab: switch between object mode and the last used edit mode.
    pub fn toggle_edit_mode(&mut self) {
        let mode = if self.sel_mode == SelMode::Object { self.last_edit_mode } else { SelMode::Object };
        self.set_mode(mode);
    }

    pub fn select_all(&mut self) {
        if self.sel_mode == SelMode::Object {
            self.sel_objects = (0..self.objects.len()).filter(|&i| self.objects[i].visible).collect();
            return;
        }
        self.sel_verts = (0..self.mesh().positions.len() as u32).collect();
        self.sel_edges = self.mesh().edges().into_iter().collect();
        self.sel_faces = (0..self.mesh().faces.len()).collect();
    }

    pub fn clear_selection(&mut self) {
        self.sel_verts.clear();
        self.sel_edges.clear();
        self.sel_faces.clear();
        self.uv.sel.clear();
    }

    /// Deselect everything in the current mode.
    pub fn deselect_all(&mut self) {
        if self.sel_mode == SelMode::Object {
            self.sel_objects.clear();
        } else {
            self.clear_selection();
        }
    }

    pub fn select_linked(&mut self) {
        let mesh = self.mesh();
        let seed: BTreeSet<usize> = match self.sel_mode {
            SelMode::Object => return,
            SelMode::Face => self.sel_faces.clone(),
            SelMode::Vertex | SelMode::Edge => {
                let verts = self.active_verts();
                (0..mesh.faces.len()).filter(|&f| mesh.faces[f].verts.iter().any(|v| verts.contains(v))).collect()
            }
        };
        let faces = mesh.linked_faces(&seed);
        self.select_faces(faces);
    }

    // ----------------------------------------------------------------- undo

    fn snapshot(&self) -> Snapshot {
        Snapshot { objects: self.objects.clone(), active: self.active, sel_objects: self.sel_objects.clone(), sel_edges: self.sel_edges.clone(), sel_verts: self.sel_verts.clone(), sel_faces: self.sel_faces.clone() }
    }

    fn restore(&mut self, s: Snapshot) {
        self.objects = s.objects;
        self.active = s.active;
        self.sel_objects = s.sel_objects;
        // UV selections refer to corners of the mesh as it was; do not carry them across an undo.
        self.uv.sel.clear();
        self.sel_verts = s.sel_verts;
        self.sel_edges = s.sel_edges;
        self.sel_faces = s.sel_faces;
    }

    /// Call before every change to the mesh.
    pub fn push_undo(&mut self) {
        self.push_step(UndoStep::Scene(self.snapshot()));
    }

    /// Record the texture's pixels as they were before a paint stroke.
    pub fn push_pixels_undo(&mut self, rgba: Arc<Vec<u8>>, size: [u32; 2]) {
        self.push_step(UndoStep::Pixels { rgba, size });
    }

    fn push_step(&mut self, step: UndoStep) {
        self.undo.push(step);
        self.edits += 1;
        // Keep at most 200 steps, and no more than about 256 MB: a snapshot of a big scene is not small.
        let size = |s: &UndoStep| match s {
            UndoStep::Pixels { rgba, .. } => rgba.len(),
            UndoStep::Scene(snap) => snap.objects.iter().map(|o| {
                o.mesh.positions.len() * 12 + o.mesh.faces.iter().map(|f| 48 + f.verts.len() * 12).sum::<usize>()
            }).sum(),
        };
        let mut total: usize = self.undo.iter().map(size).sum();
        while self.undo.len() > 200 || (total > 256 << 20 && self.undo.len() > 4) {
            total -= size(&self.undo.remove(0));
        }
        self.redo.clear();
    }

    /// Apply a step and return the step that reverses it.
    fn swap_step(&mut self, step: UndoStep) -> Option<UndoStep> {
        self.edits += 1;
        match step {
            UndoStep::Scene(s) => {
                let inverse = UndoStep::Scene(self.snapshot());
                self.restore(s);
                Some(inverse)
            }
            UndoStep::Pixels { rgba, size } => {
                let t = self.texture.as_mut()?;
                let inverse = UndoStep::Pixels { rgba: t.rgba.clone(), size: t.size };
                t.rgba = rgba;
                t.size = size;
                self.texture_changed();
                Some(inverse)
            }
        }
    }

    pub fn undo(&mut self) {
        if let Some(step) = self.undo.pop() {
            if let Some(inverse) = self.swap_step(step) {
                self.redo.push(inverse);
            }
        }
    }

    pub fn redo(&mut self) {
        if let Some(step) = self.redo.pop() {
            if let Some(inverse) = self.swap_step(step) {
                self.undo.push(inverse);
            }
        }
    }

    /// Throw away the most recent undo step and go back to it (used when a modal tool is cancelled).
    pub fn revert_last(&mut self) {
        if let Some(UndoStep::Scene(s)) = self.undo.pop() {
            self.restore(s);
        }
    }

    // ------------------------------------------------------------- mesh ops

    /// In object mode (or an empty scene) a primitive becomes a new object;
    /// in vertex / face mode it is added to the object being edited.
    pub fn add_primitive(&mut self, name: &str, prim: Mesh) {
        self.push_undo();
        if self.sel_mode == SelMode::Object || self.objects.is_empty() {
            let name = self.unique_name(name);
            self.objects.push(Object::new(name, prim));
            self.active = self.objects.len() - 1;
            self.sel_objects = [self.active].into();
            self.clear_selection();
            self.sel_mode = SelMode::Object;
            self.status = "Added object. Drag an arrow or press G to move it.".into();
        } else {
            let new_faces = self.mesh_mut().append(&prim);
            self.sel_mode = SelMode::Face;
            self.sel_verts.clear();
            self.sel_faces = new_faces;
            self.status = "Added to the current object (new faces selected).".into();
        }
    }

    pub fn delete_selection(&mut self) {
        match self.sel_mode {
            SelMode::Object => {
                if self.sel_objects.is_empty() {
                    return;
                }
                self.push_undo();
                for &i in self.sel_objects.iter().rev() {
                    self.objects.remove(i);
                }
                self.sel_objects.clear();
                self.active = self.active.min(self.objects.len().saturating_sub(1));
            }
            SelMode::Face if !self.sel_faces.is_empty() => {
                self.push_undo();
                let faces = self.sel_faces.clone();
                self.mesh_mut().delete_faces(&faces);
            }
            SelMode::Vertex if !self.sel_verts.is_empty() => {
                self.push_undo();
                let verts = self.sel_verts.clone();
                self.mesh_mut().delete_verts(&verts);
            }
            SelMode::Edge if !self.sel_edges.is_empty() => {
                // Deleting an edge takes the faces on either side of it with it.
                let faces: BTreeSet<usize> = (0..self.mesh().faces.len())
                    .filter(|&f| self.face_edges(f).iter().any(|e| self.sel_edges.contains(e)))
                    .collect();
                self.push_undo();
                self.mesh_mut().delete_faces(&faces);
            }
            _ => return,
        }
        self.clear_selection();
    }

    /// Returns true when something was duplicated (the caller then starts a move).
    pub fn duplicate_selection(&mut self) -> bool {
        if self.sel_mode == SelMode::Object {
            if self.sel_objects.is_empty() {
                return false;
            }
            self.push_undo();
            let first_new = self.objects.len();
            for i in self.sel_objects.clone() {
                let src = self.objects[i].clone();
                let name = self.unique_name(&src.name);
                self.objects.push(Object { name, ..src });
            }
            self.sel_objects = (first_new..self.objects.len()).collect();
            self.active = self.objects.len() - 1;
            return true;
        }
        let faces = self.active_faces();
        if faces.is_empty() {
            self.status = "Duplicate needs at least one whole face selected.".into();
            return false;
        }
        self.push_undo();
        let new_faces = self.mesh_mut().duplicate_faces(&faces);
        self.select_faces(new_faces);
        true
    }

    pub fn tex_size(&self) -> Vec2 {
        match &self.texture {
            Some(t) => Vec2::new(t.size[0] as f32, t.size[1] as f32),
            None => Vec2::splat(64.0),
        }
    }

    pub fn uv_op(&mut self, f: impl FnOnce(&mut Mesh, &BTreeSet<usize>)) {
        let faces = self.active_faces();
        if faces.is_empty() {
            self.status = "Select one or more faces first.".into();
            return;
        }
        self.push_undo();
        f(self.mesh_mut(), &faces);
    }

    // ---------------------------------------------------------------- files

    pub fn load_texture(&mut self, ctx: &egui::Context, path: &Path) {
        match std::fs::read(path) {
            Ok(bytes) => {
                self.set_texture(ctx, path, bytes);
            }
            Err(e) => self.status = format!("Could not load {}: {e}", path.display()),
        }
    }

    /// Use an image file's bytes as the texture. `path` is where it lives (or would live) on disk.
    /// Returns false when the bytes are not an image this build can decode.
    pub fn set_texture(&mut self, ctx: &egui::Context, path: &Path, file_bytes: Vec<u8>) -> bool {
        match image::load_from_memory(&file_bytes) {
            Ok(img) => {
                let img = img.to_rgba8();
                let size = [img.width(), img.height()];
                let color = egui::ColorImage::from_rgba_unmultiplied([size[0] as usize, size[1] as usize], img.as_raw());
                let handle = ctx.load_texture("sheet", color, egui::TextureOptions::NEAREST);
                self.tex_counter += 1;
                self.texture = Some(Texture {
                    path: path.to_path_buf(),
                    size,
                    rgba: Arc::new(img.into_raw()),
                    file_bytes,
                    handle,
                    version: self.tex_counter,
                    mtime: std::fs::metadata(path).and_then(|m| m.modified()).ok(),
                    dirty: false,
                    on_disk: path.is_file(),
                });
                self.status = format!("Texture: {} ({}x{})", path.display(), size[0], size[1]);
                true
            }
            Err(e) => {
                self.status = format!("Could not load {}: {e}", path.display());
                false
            }
        }
    }

    /// The texture's pixels were edited: refresh both the 3D view's and the 2D panels' copies.
    pub fn texture_changed(&mut self) {
        self.tex_counter += 1;
        if let Some(t) = &mut self.texture {
            t.version = self.tex_counter;
            t.dirty = true;
            let color = egui::ColorImage::from_rgba_unmultiplied([t.size[0] as usize, t.size[1] as usize], &t.rgba);
            t.handle.set(color, egui::TextureOptions::NEAREST);
        }
    }

    /// Start a blank image of the given size.
    pub fn new_canvas(&mut self, ctx: &egui::Context, width: u32, height: u32, fill: [u8; 4]) {
        let (width, height) = (width.clamp(1, 4096), height.clamp(1, 4096));
        let rgba: Vec<u8> = fill.iter().copied().cycle().take((width * height * 4) as usize).collect();
        let color = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
        let handle = ctx.load_texture("sheet", color, egui::TextureOptions::NEAREST);
        self.tex_counter += 1;
        self.texture = Some(Texture {
            path: PathBuf::from("untitled.png"),
            size: [width, height],
            rgba: Arc::new(rgba),
            file_bytes: Vec::new(),
            handle,
            version: self.tex_counter,
            mtime: None,
            dirty: true,
            on_disk: false,
        });
        // Old pixel undo steps belong to the previous image.
        self.undo.retain(|s| matches!(s, UndoStep::Scene(_)));
        self.redo.clear();
        self.uv.fit_view();
        self.status = format!("New {width}x{height} canvas (not saved yet)");
    }

    pub fn encode_png(t: &Texture) -> Result<Vec<u8>, String> {
        let img = image::RgbaImage::from_raw(t.size[0], t.size[1], t.rgba.to_vec()).ok_or("pixel buffer has the wrong size")?;
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).map_err(|e| e.to_string())?;
        Ok(out.into_inner())
    }

    /// Write the texture to `path` as a PNG and make that its file from now on.
    pub fn save_texture_to(&mut self, path: &Path) {
        let Some(t) = &mut self.texture else { return };
        let path = path.with_extension("png");
        let result = Self::encode_png(t).and_then(|bytes| std::fs::write(&path, &bytes).map(|_| bytes).map_err(|e| e.to_string()));
        match result {
            Ok(bytes) => {
                t.file_bytes = bytes;
                t.mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                t.dirty = false;
                t.on_disk = true;
                t.path = path.clone();
                self.status = format!("Saved image {}", path.display());
            }
            Err(e) => self.status = format!("Could not save {}: {e}", path.display()),
        }
    }

    /// Save the texture where it came from, or ask for a place if it has none (or is not a PNG).
    pub fn save_texture(&mut self) {
        let Some(t) = &self.texture else { return };
        let is_png = t.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"));
        if t.on_disk && is_png {
            let path = t.path.clone();
            self.save_texture_to(&path);
        } else {
            self.save_texture_as();
        }
    }

    pub fn save_texture_as(&mut self) {
        let Some(t) = &self.texture else { return };
        let name = t.path.with_extension("png").file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "untitled.png".into());
        if let Some(p) = rfd::FileDialog::new().add_filter("PNG image", &["png"]).set_file_name(name).save_file() {
            self.save_texture_to(&p);
        }
    }

    /// Add the meshes of an FBX file to the scene as new objects.
    pub fn import_fbx(&mut self, ctx: &egui::Context, path: &Path) {
        let imported = match pixelmesh::fbx_import::import_file(path) {
            Ok(i) => i,
            Err(e) => {
                self.status = format!("Could not import {}: {e}", path.display());
                return;
            }
        };
        // Importing into an untouched scene is not an unsaved change: the FBX is still there.
        let clean = self.edits == self.saved_edits;
        self.push_undo();
        if clean {
            self.saved_edits = self.edits;
        }
        let first_new = self.objects.len();
        for obj in imported.objects {
            let name = self.unique_name(&obj.name);
            self.objects.push(Object { origin: obj.origin, rotation: obj.rotation, rig: obj.rig, ..Object::new(name, obj.mesh) });
        }
        let count = self.objects.len() - first_new;
        self.sel_mode = SelMode::Object;
        self.sel_objects = (first_new..self.objects.len()).collect();
        self.active = self.objects.len() - 1;
        self.clear_selection();
        self.frame_all();

        // Pick up the file's texture, unless one is already loaded.
        let mut notes = Vec::new();
        if let Some(tex) = imported.texture {
            let name = tex.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if self.texture.is_some() {
                notes.push(format!("kept the current texture (file uses {name})"));
            } else {
                let loaded = match tex.embedded {
                    Some(bytes) => self.set_texture(ctx, &tex.path, bytes),
                    None => match std::fs::read(&tex.path) {
                        Ok(bytes) => self.set_texture(ctx, &tex.path, bytes),
                        Err(_) => false,
                    },
                };
                notes.push(if loaded { format!("texture {name}") } else { format!("texture {name} not found or unreadable") });
            }
        }
        if imported.faces_without_uvs > 0 {
            notes.push(format!("{} faces had no UVs", imported.faces_without_uvs));
        }
        let notes = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join("; ")) };
        self.remember(path);
        self.status = format!("Imported {count} object(s) from {}{notes}", path.display());
    }

    /// Reload the texture when the file changes on disk, so edits in a paint program show up live.
    fn poll_texture(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        ctx.request_repaint_after(std::time::Duration::from_millis(700));
        if now - self.last_mtime_check < 0.5 {
            return;
        }
        self.last_mtime_check = now;
        if let Some(t) = &self.texture {
            // Never reload over unsaved paint work.
            if t.dirty || !t.on_disk {
                return;
            }
            let mtime = std::fs::metadata(&t.path).and_then(|m| m.modified()).ok();
            if mtime.is_some() && mtime != t.mtime {
                let path = t.path.clone();
                self.load_texture(ctx, &path);
            }
        }
    }

    /// The scene as it is written to a project file.
    pub fn project_file(&self) -> ProjectFile {
        ProjectFile {
            version: 2,
            objects: self.objects.clone(),
            mesh: None,
            texture: self.texture.as_ref().map(|t| t.path.to_string_lossy().into_owned()),
            px_per_unit: self.px_per_unit,
            references: self.refs_to_save(),
            recovered_project: None,
            recovered_texture: None,
        }
    }

    pub fn save_project(&mut self, path: &Path) {
        let file = self.project_file();
        let result = serde_json::to_vec(&file).map_err(|e| e.to_string())
            .and_then(|bytes| std::fs::write(path, bytes).map_err(|e| e.to_string()));
        match result {
            Ok(()) => {
                self.project_path = Some(path.to_path_buf());
                self.saved_edits = self.edits;
                self.remember(path);
                self.status = format!("Saved {}", path.display());
            }
            Err(e) => self.status = format!("Save failed: {e}"),
        }
    }

    pub fn open_project(&mut self, ctx: &egui::Context, path: &Path) {
        let result = std::fs::read(path).map_err(|e| e.to_string())
            .and_then(|bytes| serde_json::from_slice::<ProjectFile>(&bytes).map_err(|e| e.to_string()));
        match result {
            Ok(mut file) => {
                if let Some(mesh) = file.mesh.take() {
                    file.objects.push(Object::new("Object", mesh));
                }
                let valid = file.objects.iter().all(|o| {
                    o.mesh.faces.iter().all(|f| {
                        f.verts.len() >= 3 && f.verts.len() == f.uvs.len()
                            && f.verts.iter().all(|&v| (v as usize) < o.mesh.positions.len())
                    })
                });
                if !valid {
                    self.status = format!("{} is not a valid project file", path.display());
                    return;
                }
                self.objects = std::mem::take(&mut file.objects);
                self.active = 0;
                self.sel_objects = if self.objects.is_empty() { BTreeSet::new() } else { [0].into() };
                self.sel_mode = SelMode::Object;
                self.px_per_unit = file.px_per_unit;
                self.clear_selection();
                self.undo.clear();
                self.redo.clear();
                self.texture = None;
                self.project_path = Some(path.to_path_buf());
                self.saved_edits = self.edits;
                self.status = format!("Opened {}", path.display());
                if let Some(tex) = &file.texture {
                    self.load_texture(ctx, Path::new(tex));
                }
                self.refs = [None, None, None];
                for r in &file.references {
                    self.load_reference(ctx, r);
                }
                if file.recovered_project.is_some() || file.recovered_texture.is_some() || path == self.autosave.project_path().as_deref().unwrap_or(Path::new("")) {
                    self.finish_recovery(&file);
                } else {
                    self.remember(path);
                }
            }
            Err(e) => self.status = format!("Open failed: {e}"),
        }
    }

    // ------------------------------------------------------------------- ui

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("New").clicked() {
                    self.push_undo();
                    self.refs = [None, None, None];
                    self.objects.clear();
                    self.sel_objects.clear();
                    self.active = 0;
                    self.sel_mode = SelMode::Object;
                    self.clear_selection();
                    self.project_path = None;
                }
                if ui.button("Open…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("PixelMesh project", &["pmesh"]).pick_file() {
                        self.open_project(&ctx, &p);
                    }
                }
                self.recent_menu(ui, &ctx);
                if ui.button("Save").clicked() {
                    match self.project_path.clone() {
                        Some(p) => self.save_project(&p),
                        None => self.save_as(),
                    }
                }
                if ui.button("Save as…").clicked() {
                    self.save_as();
                }
                ui.separator();
                if ui.button("New image…").clicked() {
                    self.show_uv = true;
                    self.left_tab = LeftTab::Paint;
                    self.paint.open_new_dialog(self.texture.as_ref().map(|t| t.size));
                }
                if ui.button("Load image…").clicked() {
                    self.pick_texture(&ctx);
                }
                if ui.add_enabled(self.texture.is_some(), egui::Button::new("Save image   Ctrl+S")).clicked() {
                    self.save_texture();
                }
                ui.separator();
                if ui.button("Import FBX…").on_hover_text("Add the meshes of an FBX file to this scene").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("FBX", &["fbx"]).pick_file() {
                        self.import_fbx(&ctx, &p);
                    }
                }
                if ui.button("Export FBX…").clicked() {
                    self.pick_export();
                }
                if ui.button("Export FBX per group…").on_hover_text("Write one FBX per name group into a folder: every Doodad_ object into Doodad.fbx, and so on. Objects without a group go into Other.fbx.").clicked() {
                    self.pick_export_groups();
                }
                ui.checkbox(&mut self.export_selected, "Export selected objects only");
                ui.checkbox(&mut self.embed_texture, "Embed texture in FBX");
                ui.separator();
                if ui.button("Quit").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Edit", |ui| {
                if ui.add_enabled(!self.undo.is_empty(), egui::Button::new("Undo   Ctrl+Z")).clicked() {
                    self.undo();
                }
                if ui.add_enabled(!self.redo.is_empty(), egui::Button::new("Redo   Ctrl+Shift+Z")).clicked() {
                    self.redo();
                }
                ui.separator();
                if ui.button("Copy UVs   Ctrl+C").on_hover_text("Remember the UVs of the selected faces").clicked() {
                    self.copy_uvs();
                }
                if ui.add_enabled(!self.uv_clipboard.is_empty(), egui::Button::new("Paste UVs   Ctrl+V")).on_hover_text("Give the selected faces the copied UVs").clicked() {
                    self.paste_uvs();
                }
            });
            ui.menu_button("View", |ui| {
                for (view, keys) in VIEWS.iter().zip(["1", "Ctrl+1", "3", "Ctrl+3", "7", "Ctrl+7"]) {
                    if ui.button(format!("{}   {keys}", view.0)).clicked() {
                        self.set_view(view.1, view.2);
                    }
                }
                if ui.button("Opposite side   9").clicked() {
                    self.flip_view();
                }
                if ui.checkbox(&mut self.camera.ortho, "Orthographic   5").changed() {
                    self.auto_ortho = false;
                }
                ui.separator();
                if ui.button("Hide selected   H").clicked() {
                    self.hide_selected();
                }
                if ui.button("Show only selected   Shift+H").clicked() {
                    self.isolate_selected();
                }
                if ui.button("Show everything   Alt+H").clicked() {
                    self.show_all();
                }
                ui.checkbox(&mut self.show_density, "Texel density check").on_hover_text("Tint faces whose pixels per unit differ from the setting in UV Mapping: blue = too few pixels (stretched), red = too many");
                ui.separator();
                ui.checkbox(&mut self.show_uv, "UV / Paint panel   U");
                ui.checkbox(&mut self.show_gizmo, "Transform handles");
                ui.checkbox(&mut self.xray, "X-ray   Alt+Z").on_hover_text("See through the mesh: faces turn transparent, and edges and vertices behind them show and can be selected");
                if ui.button("Frame selected   .").clicked() {
                    self.frame_selected();
                }
                if ui.button("Frame all   Home").clicked() {
                    self.frame_all();
                }
            });
            ui.separator();
            ui.toggle_value(&mut self.show_uv, "UV / Paint panel").on_hover_text("Show or hide the UV editor and paint panel (U)");
        });
    }

    pub fn save_as(&mut self) {
        if let Some(p) = rfd::FileDialog::new().add_filter("PixelMesh project", &["pmesh"]).set_file_name("model.pmesh").save_file() {
            self.save_project(&p);
        }
    }

    pub fn pick_texture(&mut self, ctx: &egui::Context) {
        if let Some(p) = rfd::FileDialog::new().add_filter("Image", &["png", "jpg", "jpeg", "bmp", "tga"]).pick_file() {
            self.load_texture(ctx, &p);
        }
    }


    /// Look straight along an axis. These views are orthographic (no perspective), which is
    /// what you want for lining things up; orbiting afterwards returns to perspective.
    pub fn set_view(&mut self, yaw: f32, pitch: f32) {
        self.auto_ortho |= !self.camera.ortho;
        self.camera.yaw = yaw;
        self.camera.pitch = pitch;
        self.camera.ortho = true;
    }

    /// Look from the opposite side.
    pub fn flip_view(&mut self) {
        self.camera.yaw += std::f32::consts::PI;
        self.camera.pitch = -self.camera.pitch;
    }

    /// Name of the axis view the camera is in, if it is in one.
    pub fn view_name(&self) -> Option<&'static str> {
        let tau = std::f32::consts::TAU;
        VIEWS.iter().find(|v| {
            let dyaw = (self.camera.yaw - v.1).rem_euclid(tau);
            let same_pitch = (self.camera.pitch - v.2).abs() < 1e-3;
            // Straight up or down, the heading does not matter.
            same_pitch && (v.2.abs() > 1.5 || dyaw < 1e-3 || dyaw > tau - 1e-3)
        }).map(|v| v.0)
    }

    /// Centre the view on the selection: the selected objects, or in an edit mode the
    /// selected vertices / edges / faces (the whole object if nothing is selected).
    pub fn frame_selected(&mut self) {
        let mut pts: Vec<Vec3> = if self.sel_mode == SelMode::Object {
            self.sel_objects.iter().filter_map(|&i| self.objects.get(i)).flat_map(|o| o.display_mesh().positions.clone()).collect()
        } else {
            self.active_verts().iter().map(|&v| self.mesh().positions[v as usize]).collect()
        };
        if pts.is_empty() {
            pts = self.objects.get(self.active).map(|o| o.display_mesh().positions.clone()).unwrap_or_default();
        }
        if pts.is_empty() {
            self.status = "Nothing to centre on.".into();
            return;
        }
        let lo = pts.iter().fold(Vec3::splat(f32::MAX), |a, p| a.min(*p));
        let hi = pts.iter().fold(Vec3::splat(f32::MIN), |a, p| a.max(*p));
        self.camera.target = (lo + hi) * 0.5;
        self.camera.distance = ((hi - lo).length() * 1.6).max(1.5);
    }

    pub fn frame_all(&mut self) {
        let pts: Vec<Vec3> = self.objects.iter().filter(|o| o.visible).flat_map(|o| o.mesh.positions.iter().copied()).collect();
        if pts.is_empty() {
            self.camera = Camera::default();
            return;
        }
        let lo = pts.iter().fold(Vec3::splat(f32::MAX), |a, p| a.min(*p));
        let hi = pts.iter().fold(Vec3::splat(f32::MIN), |a, p| a.max(*p));
        self.camera.target = (lo + hi) * 0.5;
        self.camera.distance = ((hi - lo).length() * 1.6).max(1.0);
    }

    /// X/Y/Z fields for the centre of the selection; editing them moves it.
    pub fn position_fields(&mut self, ui: &mut egui::Ui) {
        let object_mode = self.sel_mode == SelMode::Object;
        let targets = self.transform_targets();
        let objs = self.transform_objects();
        // What the numbers show: an object's origin, or the middle of the selected geometry.
        let centre = if objs.len() == 1 {
            self.objects[objs[0]].origin
        } else if !objs.is_empty() && self.origin_only {
            objs.iter().map(|&i| self.objects[i].origin).sum::<Vec3>() / objs.len() as f32
        } else if !targets.is_empty() {
            targets.iter().map(|&(o, v)| self.objects[o].mesh.positions[v as usize]).sum::<Vec3>() / targets.len() as f32
        } else {
            return;
        };
        let muted = egui::Color32::from_rgb(138, 144, 156);
        let mut edited = centre;
        ui.horizontal(|ui| {
            let label = if object_mode && self.origin_only { "Origin" } else { "Pos" };
            ui.label(egui::RichText::new(label).color(muted)).on_hover_text(if object_mode {
                "Position of the object's origin"
            } else {
                "Middle of the selection"
            });
            for (axis, label) in ["X ", "Y ", "Z "].into_iter().enumerate() {
                let r = ui.add(egui::DragValue::new(&mut edited[axis]).speed(0.01).prefix(label).max_decimals(3));
                if r.drag_started() || r.gained_focus() {
                    self.push_undo();
                }
            }
        });
        let delta = edited - centre;
        if delta != Vec3::ZERO {
            for (o, v) in targets {
                self.objects[o].mesh.positions[v as usize] += delta;
            }
            for &i in &objs {
                self.objects[i].origin += delta;
            }
        }

        // Rotation of the active object, about its origin.
        if !(object_mode && self.sel_objects.contains(&self.active) && self.active < self.objects.len()) {
            self.size_fields(ui);
            return;
        }
        let old = self.objects[self.active].rotation;
        let mut new = old;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Rot").color(muted)).on_hover_text("Rotation of the active object about its origin, in degrees (applied X, then Y, then Z)");
            for (axis, label) in ["X ", "Y ", "Z "].into_iter().enumerate() {
                let r = ui.add(egui::DragValue::new(&mut new[axis]).speed(1.0).prefix(label).suffix("°").max_decimals(2));
                if r.drag_started() || r.gained_focus() {
                    self.push_undo();
                }
            }
        });
        if new != old {
            let turn = pixelmesh::xform::euler_quat(new) * pixelmesh::xform::euler_quat(old).inverse();
            let origin_only = self.origin_only;
            let obj = &mut self.objects[self.active];
            // With "origin only" on, just the recorded orientation changes; the geometry stays put.
            if !origin_only {
                for p in &mut obj.mesh.positions {
                    *p = obj.origin + turn * (*p - obj.origin);
                }
            }
            obj.rotation = new;
        }
        self.size_fields(ui);
    }

    pub fn extrude(&mut self) {
        if self.sel_mode == SelMode::Object {
            self.status = "Extrude works on faces: press Tab or F, select faces, then E.".into();
            return;
        }
        let faces = self.active_faces();
        if faces.is_empty() {
            self.status = "Extrude needs at least one whole face selected.".into();
            return;
        }
        self.push_undo();
        let normal = self.mesh_mut().extrude_faces(&faces);
        self.select_faces(faces);
        // The undo step already exists, so the modal must not add another one.
        self.start_modal_no_undo(crate::viewport::ModalKind::Grab, Some(normal));
    }

    pub fn start_inset(&mut self) {
        if self.sel_mode == SelMode::Object {
            self.status = "Inset works on faces: press Tab or F, select faces, then I.".into();
            return;
        }
        let faces = self.active_faces();
        if faces.is_empty() {
            self.status = "Inset needs at least one whole face selected.".into();
            return;
        }
        self.push_undo();
        self.op = Some(crate::viewport::OpModal::new(crate::viewport::OpKind::Inset, self.mesh().clone(), faces, BTreeSet::new()));
    }

    /// Inset or bevel picked from the side panel: the tool is selected, and the change itself
    /// starts when the mouse is pressed and dragged in the 3D view. Picking it again puts it away.
    pub fn arm_op(&mut self, kind: crate::viewport::OpKind) {
        if self.op.as_ref().is_some_and(|op| op.waiting(kind)) {
            self.revert_last();
            return;
        }
        if self.op.as_ref().is_some_and(|op| op.armed) {
            self.revert_last();
        }
        if self.busy() {
            return;
        }
        match kind {
            crate::viewport::OpKind::Inset => self.start_inset(),
            crate::viewport::OpKind::Bevel => self.start_bevel(),
        }
        if let Some(op) = &mut self.op {
            op.armed = true;
        }
    }

    pub fn start_bevel(&mut self) {
        let mesh = self.mesh();
        let edges: BTreeSet<(u32, u32)> = match self.sel_mode {
            SelMode::Object => {
                self.status = "Bevel works on edges: press Tab, select faces or vertices, then Ctrl+B.".into();
                return;
            }
            // Face mode: every edge of the selected faces.
            SelMode::Face => self.sel_faces.iter().flat_map(|&f| {
                let v = &mesh.faces[f].verts;
                (0..v.len()).map(|i| (v[i].min(v[(i + 1) % v.len()]), v[i].max(v[(i + 1) % v.len()]))).collect::<Vec<_>>()
            }).collect(),
            SelMode::Edge => self.sel_edges.clone(),
            // Vertex mode: every edge with both ends selected.
            SelMode::Vertex => mesh.edges().into_iter()
                .filter(|(a, b)| self.sel_verts.contains(a) && self.sel_verts.contains(b))
                .collect(),
        };
        if edges.is_empty() {
            self.status = "Bevel needs edges: select faces, or the vertices at both ends of an edge.".into();
            return;
        }
        self.push_undo();
        let mut op = crate::viewport::OpModal::new(crate::viewport::OpKind::Bevel, self.mesh().clone(), BTreeSet::new(), edges);
        op.segments = self.bevel_segments.max(1);
        self.op = Some(op);
    }

    /// Join the selected faces into single polygons (one per connected group).
    pub fn merge_selected_faces(&mut self) {
        if self.sel_mode == SelMode::Object {
            self.status = "Merge faces works in an edit mode: press Tab, select two or more adjoining faces.".into();
            return;
        }
        let faces = self.active_faces();
        if faces.len() < 2 {
            self.status = "Merge faces needs two or more adjoining faces selected.".into();
            return;
        }
        self.push_undo();
        let (new, skipped) = self.mesh_mut().merge_faces(&faces);
        if new.is_empty() {
            self.revert_last();
            self.status = if skipped > 0 {
                "Could not merge: the selection's outline is not a single loop (it has a hole or only touches at a point).".into()
            } else {
                "Nothing to merge: the selected faces do not share an edge.".into()
            };
            return;
        }
        let count = new.len();
        self.select_faces(new);
        self.status = format!("Merged into {count} face(s){}", if skipped > 0 { format!(", {skipped} group(s) skipped") } else { String::new() });
    }

    /// Lay the UVs out automatically: the selected objects (object mode), or the selected
    /// faces of the object being edited (all of it if none are selected).
    pub fn unwrap_selection(&mut self) {
        let mut jobs: Vec<(usize, BTreeSet<usize>)> = if self.sel_mode == SelMode::Object {
            let mut ids: Vec<usize> = self.sel_objects.iter().copied().collect();
            if ids.is_empty() && self.active < self.objects.len() {
                ids.push(self.active);
            }
            ids.into_iter().map(|i| (i, (0..self.objects[i].mesh.faces.len()).collect())).collect()
        } else {
            let mut faces = self.active_faces();
            if faces.is_empty() {
                faces = (0..self.mesh().faces.len()).collect();
            }
            vec![(self.active, faces)]
        };
        jobs.retain(|(i, faces)| *i < self.objects.len() && !faces.is_empty());
        if jobs.is_empty() {
            self.status = "Nothing to unwrap.".into();
            return;
        }
        self.push_undo();
        let tex = self.tex_size();
        let opt = pixelmesh::unwrap::UnwrapOptions {
            px_per_unit: self.px_per_unit,
            texture: (tex.x as u32, tex.y as u32),
            padding: self.uv_padding,
            seam_angle: self.seam_angle,
        };
        let wanted: std::collections::HashMap<usize, BTreeSet<usize>> = jobs.into_iter().collect();
        let mut meshes: Vec<(&mut Mesh, BTreeSet<usize>)> = self.objects.iter_mut().enumerate()
            .filter_map(|(i, o)| wanted.get(&i).map(|faces| (&mut o.mesh, faces.clone())))
            .collect();
        let r = pixelmesh::unwrap::unwrap(&mut meshes, &opt);
        self.uv.sel.clear();
        self.status = if r.px_per_unit == opt.px_per_unit {
            format!("Unwrapped into {} islands at {} px per unit.", r.islands, r.px_per_unit)
        } else {
            format!(
                "Unwrapped into {} islands at {} px per unit: {} px per unit would need a {}x{} texture, this one is {}x{}.",
                r.islands, (r.px_per_unit * 100.0).round() / 100.0, opt.px_per_unit, r.needed.0, r.needed.1, opt.texture.0, opt.texture.1
            )
        };
    }

    /// Right-click menu of the 3D view.
    pub fn context_menu(&mut self, ui: &mut egui::Ui) {
        use crate::viewport::ModalKind;
        ui.set_min_width(170.0);
        if self.sel_mode == SelMode::Object {
            let n = self.sel_objects.len();
            if ui.add_enabled(n > 0, egui::Button::new("Edit faces   Tab")).clicked() {
                self.toggle_edit_mode();
            }
            ui.separator();
            if ui.add_enabled(n > 0, egui::Button::new("Duplicate   Shift+D")).clicked() && self.duplicate_selection() {
                self.start_modal_no_undo(ModalKind::Grab, None);
            }
            if ui.add_enabled(n >= 2, egui::Button::new("Merge objects   Ctrl+J")).clicked() {
                self.merge_selected();
            }
            ui.separator();
            if ui.add_enabled(n > 0, egui::Button::new("Hide   H")).clicked() {
                self.hide_selected();
            }
            if ui.add_enabled(n > 0, egui::Button::new("Show only this   Shift+H")).clicked() {
                self.isolate_selected();
            }
            if ui.button("Show everything   Alt+H").clicked() {
                self.show_all();
            }
            ui.separator();
            if ui.add_enabled(n > 0, egui::Button::new(if n > 1 { "Delete objects   X" } else { "Delete object   X" })).clicked() {
                self.delete_selection();
            }
            return;
        }
        let faces = self.active_faces().len();
        let any = !self.active_verts().is_empty();
        let delete_label = match self.sel_mode {
            SelMode::Vertex => "Delete vertices   X",
            SelMode::Edge => "Delete edges   X",
            _ => "Delete faces   X",
        };
        if ui.add_enabled(any, egui::Button::new(delete_label)).clicked() {
            self.delete_selection();
        }
        if ui.add_enabled(faces >= 2, egui::Button::new("Merge faces   M")).clicked() {
            self.merge_selected_faces();
        }
        if ui.add_enabled(faces > 0, egui::Button::new("Subdivide")).clicked() {
            self.subdivide_selection();
        }
        if ui.add_enabled(any, egui::Button::new("Bridge")).clicked() {
            self.bridge_selection();
        }
        if ui.add_enabled(any, egui::Button::new("Fill hole")).clicked() {
            self.fill_selection();
        }
        ui.separator();
        if ui.add_enabled(faces > 0, egui::Button::new("Copy UVs   Ctrl+C")).clicked() {
            self.copy_uvs();
        }
        if ui.add_enabled(faces > 0 && !self.uv_clipboard.is_empty(), egui::Button::new("Paste UVs   Ctrl+V")).clicked() {
            self.paste_uvs();
        }
        ui.separator();
        if ui.add_enabled(faces > 0, egui::Button::new("Extrude   E")).clicked() {
            self.extrude();
        }
        if ui.add_enabled(faces > 0, egui::Button::new("Inset   I")).clicked() {
            self.start_inset();
        }
        if ui.add_enabled(any, egui::Button::new("Bevel   Ctrl+B")).clicked() {
            self.start_bevel();
        }
        if ui.button("Loop cut   Ctrl+R").clicked() {
            self.start_loop_cut();
        }
        if ui.button("Knife   K").clicked() {
            self.start_knife();
        }
        if ui.add_enabled(self.sel_mode != SelMode::Face, egui::Button::new("Make face   F")).clicked() {
            self.make_face();
        }
        ui.separator();
        if ui.add_enabled(faces > 0, egui::Button::new("Duplicate   Shift+D")).clicked() && self.duplicate_selection() {
            self.start_modal_no_undo(ModalKind::Grab, None);
        }
        if ui.add_enabled(faces > 0, egui::Button::new("Flip normals")).clicked() {
            let f = self.active_faces();
            self.push_undo();
            self.mesh_mut().flip_faces(&f);
        }
        if ui.add_enabled(any, egui::Button::new("Select linked   L")).clicked() {
            self.select_linked();
        }
    }

    pub fn start_loop_cut(&mut self) {
        if self.mesh().faces.is_empty() {
            self.status = "Loop cut needs an object with faces.".into();
            return;
        }
        self.loop_cut = Some(crate::viewport::LoopCut::new());
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() || self.busy() || self.paint.is_painting() {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::S)) {
            // Save whatever has somewhere to go: the image, and the project if it has a file.
            if self.texture.as_ref().is_some_and(|t| t.dirty) {
                self.save_texture();
            }
            if let Some(p) = self.project_path.clone() {
                self.save_project(&p);
            }
        }
        // Copy / paste act on whichever panel the mouse is over.
        let (copy, cut, paste) = crate::scene::clipboard_keys(ctx);
        if copy || cut || paste {
            let over_view = ctx.pointer_latest_pos().is_some_and(|p| self.viewport_rect.contains(p));
            let painting = self.show_uv && self.left_tab == LeftTab::Paint && !over_view;
            if painting {
                self.paint_clipboard(ctx, copy, cut, paste);
            } else if copy {
                self.copy_uvs();
            } else if paste {
                self.paste_uvs();
            }
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::J)) {
            self.merge_selected();
        }
        let (undo, redo) = ctx.input_mut(|i| {
            let redo = i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Z)
                || i.consume_key(egui::Modifiers::COMMAND, Key::Y);
            (i.consume_key(egui::Modifiers::COMMAND, Key::Z), redo)
        });
        if redo {
            self.redo();
        } else if undo {
            self.undo();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // PIXELMESH_PROFILE=1 prints how long building each frame takes (and repaints continuously).
        let profile_start = std::time::Instant::now();
        let profiling = std::env::var_os("PIXELMESH_PROFILE").is_some();
        if profiling {
            ctx.request_repaint();
        }
        let _report = Defer(Some(move || {
            if profiling {
                use std::sync::atomic::{AtomicU64, Ordering};
                static FRAMES: AtomicU64 = AtomicU64::new(0);
                static MICROS: AtomicU64 = AtomicU64::new(0);
                let total = MICROS.fetch_add(profile_start.elapsed().as_micros() as u64, Ordering::Relaxed);
                let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 20 == 0 {
                    eprintln!("ui: {:.2} ms/frame over the last 20 frames", (total + profile_start.elapsed().as_micros() as u64) as f64 / 20_000.0);
                    MICROS.store(0, Ordering::Relaxed);
                }
            }
        }));
        // Files handed over by the system: double-clicked, "Open With", dropped on the Dock icon.
        for path in crate::open_files::take() {
            self.open_path(&ctx, &path);
        }
        self.poll_texture(&ctx);
        self.shortcuts(&ctx);
        if let Some(text) = self.clipboard_marker.take() {
            ctx.copy_text(text.into());
        }
        self.autosave_tick(&ctx);
        self.scene_dialogs(&ctx);
        self.rig_sync();
        self.rig_tick(&ctx);

        // Menus and tools are locked while a move / rotate / scale is in progress.
        let idle = !self.busy();
        egui::Panel::top("menu").show(ui, |ui| ui.add_enabled_ui(idle, |ui| self.menu_bar(ui)));
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(&self.status);
            });
        });
        egui::Panel::right("tools").resizable(false).exact_size(272.0).show(ui, |ui| ui.add_enabled_ui(idle, |ui| self.tool_panel(ui)));
        if self.show_uv {
            egui::Panel::left("uv").resizable(true).default_size(440.0).min_size(200.0).show(ui, |ui| {
                ui.add_enabled_ui(idle, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.left_tab, LeftTab::Uv, "UV editor");
                        ui.selectable_value(&mut self.left_tab, LeftTab::Paint, "Paint");
                        if let Some(t) = &self.texture {
                            let name = t.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            ui.weak(format!("{name}{}  {}x{}", if t.dirty { " *" } else { "" }, t.size[0], t.size[1]));
                        }
                    });
                    ui.separator();
                    match self.left_tab {
                        LeftTab::Uv => self.uv_editor(ui),
                        LeftTab::Paint => self.paint_editor(ui),
                    }
                })
            });
        }
        if self.rig.mode == crate::rig_ui::RigMode::Pose {
            egui::Panel::bottom("timeline").resizable(false).show(ui, |ui| ui.add_enabled_ui(idle, |ui| self.timeline_panel(ui)));
        }
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| self.viewport(ui));
    }

    /// Tab switches object / edit mode. It has to be removed from the input before egui
    /// sees it, otherwise egui also moves keyboard focus to the next widget.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let is_tab = |e: &egui::Event| matches!(e, egui::Event::Key { key: Key::Tab, .. });
        let pressed = raw.events.iter().any(|e| matches!(e, egui::Event::Key { key: Key::Tab, pressed: true, repeat: false, .. }));
        raw.events.retain(|e| !is_tab(e));
        if pressed && !self.busy() && !ctx.egui_wants_keyboard_input() {
            // Tab out of a rig mode goes back to modelling the object.
            if self.rig.mode != crate::rig_ui::RigMode::Off {
                self.set_rig_mode(crate::rig_ui::RigMode::Off);
            }
            self.toggle_edit_mode();
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let (Some(gl), Some(r)) = (gl, &self.renderer) {
            r.lock().unwrap().destroy(gl);
        }
        // A clean exit leaves nothing to recover.
        self.autosave.clear();
    }
}

/// The six axis views: name, yaw, pitch. "Front" looks at the side of the model facing +Z.
pub const VIEWS: [(&str, f32, f32); 6] = [
    ("Front", 0.0, 0.0),
    ("Back", std::f32::consts::PI, 0.0),
    ("Right", std::f32::consts::FRAC_PI_2, 0.0),
    ("Left", -std::f32::consts::FRAC_PI_2, 0.0),
    ("Top", 0.0, 1.5707),
    ("Bottom", 0.0, -1.5707),
];

/// Runs a closure when dropped (end of scope).
struct Defer<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for Defer<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}
