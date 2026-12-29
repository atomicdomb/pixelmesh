//! FBX import, built on the ufbx parser (binary and ASCII FBX, old and new versions).
//!
//! Every mesh node becomes one object. Node transforms, the file's up axis
//! and its unit are all baked into the vertices, so whatever the source
//! application used, the result is Y-up in metres like the rest of the editor.
//!
//! A skinned mesh also brings its skeleton, weights and animation. Bones keep their place
//! and hierarchy; their poses are re-expressed in the editor's own terms (see `rig.rs`) by
//! sampling the animation on every frame, so whatever curves, bone orientations or
//! pre-rotations the file used, the mesh moves the same way here.

use crate::mesh::{Face, Mesh};
use crate::rig::{Clip, Ease, Pose, Rig};
use glam::{DAffine3, DVec3, Vec2, Vec3};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub struct ImportedObject {
    pub name: String,
    /// Geometry in world space.
    pub mesh: Mesh,
    /// The node's pivot in world space.
    pub origin: Vec3,
    /// The node's world orientation as XYZ Euler angles in degrees.
    pub rotation: Vec3,
    /// Skeleton, weights and clips, if the mesh was skinned (empty otherwise).
    pub rig: Rig,
}

pub struct ImportedTexture {
    /// Where the texture file should be (it may not exist when the image was embedded).
    pub path: PathBuf,
    /// The embedded image file, if the FBX carried one.
    pub embedded: Option<Vec<u8>>,
}

pub struct Imported {
    pub objects: Vec<ImportedObject>,
    /// First diffuse / base-colour texture found on the imported meshes.
    pub texture: Option<ImportedTexture>,
    /// How many faces had no UVs and were given a default mapping.
    pub faces_without_uvs: usize,
}

pub fn import_file(path: &Path) -> Result<Imported, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    import_bytes(&bytes, path.parent().unwrap_or(Path::new(".")))
}

/// `base_dir` is the folder relative texture paths are resolved against.
pub fn import_bytes(bytes: &[u8], base_dir: &Path) -> Result<Imported, String> {
    let opts = ufbx::LoadOpts {
        // Convert to the editor's convention while loading.
        target_axes: ufbx::CoordinateAxes::right_handed_y_up(),
        target_unit_meters: 1.0,
        ..Default::default()
    };
    let scene = ufbx::load_memory(bytes, opts).map_err(|e| format!("not a readable FBX file ({})", e.description))?;

    let mut out = Imported { objects: Vec::new(), texture: None, faces_without_uvs: 0 };
    let mut skeletons: Vec<(usize, Skeleton)> = Vec::new();
    for node in &scene.nodes {
        let Some(fm) = &node.mesh else { continue };
        let to_world = &node.geometry_to_world;
        let mut mesh = Mesh::default();
        for v in fm.vertices.iter() {
            let p = ufbx::transform_position(to_world, *v);
            mesh.positions.push(Vec3::new(p.x as f32, p.y as f32, p.z as f32));
        }
        // A mirrored node (negative scale) turns every face inside out; undo that.
        let mirrored = ufbx::matrix_determinant(to_world) < 0.0;
        let has_uv = fm.vertex_uv.exists;
        let mut missing_uv: BTreeSet<usize> = BTreeSet::new();
        for face in fm.faces.iter() {
            let mut verts: Vec<u32> = Vec::new();
            let mut uvs: Vec<Vec2> = Vec::new();
            for k in 0..face.num_indices as usize {
                let ix = face.index_begin as usize + k;
                let v = fm.vertex_indices[ix];
                // Drop repeated corners (zero-length edges).
                if verts.last() == Some(&v) {
                    continue;
                }
                verts.push(v);
                uvs.push(if has_uv {
                    let uv = fm.vertex_uv.values[fm.vertex_uv.indices[ix] as usize];
                    Vec2::new(uv.x as f32, uv.y as f32)
                } else {
                    Vec2::ZERO
                });
            }
            if verts.len() > 1 && verts.first() == verts.last() {
                verts.pop();
                uvs.pop();
            }
            if verts.len() < 3 {
                continue; // points and lines
            }
            if mirrored {
                verts.reverse();
                uvs.reverse();
            }
            if !has_uv {
                missing_uv.insert(mesh.faces.len());
            }
            mesh.faces.push(Face { verts, uvs });
        }
        if mesh.faces.is_empty() {
            continue;
        }
        // Remember which file vertex each kept vertex was: the skin weights are listed per file vertex.
        let mut used = vec![false; mesh.positions.len()];
        for f in &mesh.faces {
            for &v in &f.verts {
                used[v as usize] = true;
            }
        }
        let kept: Vec<usize> = (0..used.len()).filter(|&v| used[v]).collect();
        mesh.remove_unused_verts();
        let skeleton = read_skeleton(node, fm, &kept, &mesh);
        out.faces_without_uvs += missing_uv.len();
        mesh.uv_fit_each(&missing_uv);

        if out.texture.is_none() {
            out.texture = node.materials.iter().find_map(|m| texture_of(m, base_dir));
        }
        // Pivot and orientation of the node itself (scale is baked into the vertices).
        let w = &node.node_to_world;
        let origin = Vec3::new(w.m03 as f32, w.m13 as f32, w.m23 as f32);
        let mut axes = glam::Mat3::from_cols(
            Vec3::new(w.m00 as f32, w.m10 as f32, w.m20 as f32).normalize_or(Vec3::X),
            Vec3::new(w.m01 as f32, w.m11 as f32, w.m21 as f32).normalize_or(Vec3::Y),
            Vec3::new(w.m02 as f32, w.m12 as f32, w.m22 as f32).normalize_or(Vec3::Z),
        );
        if axes.determinant() < 0.0 {
            axes.x_axis = -axes.x_axis; // mirrored node: a rotation cannot express the flip
        }
        let rotation = crate::xform::quat_euler(glam::Quat::from_mat3(&axes));
        let name = if node.element.name.is_empty() { "Object".to_string() } else { node.element.name.to_string() };
        let rig = skeleton.as_ref().map(|s| s.rig.clone()).unwrap_or_default();
        if let Some(s) = skeleton {
            skeletons.push((out.objects.len(), s));
        }
        out.objects.push(ImportedObject { name, mesh, origin, rotation, rig });
    }
    if out.objects.is_empty() {
        return Err("the file contains no meshes".into());
    }
    if !skeletons.is_empty() {
        for (object, clips) in read_clips(&scene, &skeletons) {
            out.objects[object].rig.clips = clips;
        }
    }
    Ok(out)
}

fn affine(m: &ufbx::Matrix) -> DAffine3 {
    DAffine3::from_cols(DVec3::new(m.m00, m.m10, m.m20), DVec3::new(m.m01, m.m11, m.m21), DVec3::new(m.m02, m.m12, m.m22), DVec3::new(m.m03, m.m13, m.m23))
}

/// A mesh's bones as read from the file, with what is needed to convert its animation.
struct Skeleton {
    rig: Rig,
    /// For each bone: its node in the file, and where that node stood when the skin was bound.
    nodes: Vec<(usize, DAffine3)>,
}

fn read_skeleton(node: &ufbx::Node, fm: &ufbx::Mesh, kept: &[usize], mesh: &Mesh) -> Option<Skeleton> {
    let skin = fm.skin_deformers.iter().next()?;
    let to_world = affine(&node.geometry_to_world);
    // Bones that hold vertices, each with its bind position, plus the bones above them.
    let mut bound: std::collections::HashMap<usize, DAffine3> = std::collections::HashMap::new();
    let mut chain: Vec<&ufbx::Node> = Vec::new();
    for cluster in skin.clusters.iter() {
        let Some(bone) = cluster.bone_node.as_ref() else { continue };
        bound.insert(bone.element.typed_id as usize, to_world * affine(&cluster.geometry_to_bone).inverse());
        let mut at: Option<&ufbx::Node> = Some(bone);
        while let Some(n) = at.filter(|n| !n.is_root) {
            let id = n.element.typed_id as usize;
            if (n.bone.is_none() && !bound.contains_key(&id)) || chain.iter().any(|c| c.element.typed_id as usize == id) {
                break;
            }
            chain.push(n);
            at = n.parent.as_deref();
        }
    }
    if chain.is_empty() {
        return None;
    }
    // The file lists parents before their children.
    chain.sort_by_key(|n| n.element.typed_id);
    let index_of = |id: usize| chain.iter().position(|n| n.element.typed_id as usize == id);
    let mut rig = Rig::default();
    let mut nodes = Vec::new();
    for n in &chain {
        let id = n.element.typed_id as usize;
        let bind = bound.get(&id).copied().unwrap_or_else(|| affine(&n.node_to_world));
        let head = bind.translation.as_vec3();
        let parent = n.parent.as_deref().and_then(|p| index_of(p.element.typed_id as usize));
        let name = if n.element.name.is_empty() { "Bone".to_string() } else { n.element.name.to_string() };
        let name = rig.unique_name(&name);
        rig.add_bone(name, parent, head, head);
        nodes.push((id, bind));
    }
    // Tails. FBX bones are only joints, so where each one ends has to be worked out.
    let size = mesh.positions.iter().fold(None, |acc: Option<(Vec3, Vec3)>, &p| Some(acc.map_or((p, p), |(lo, hi)| (lo.min(p), hi.max(p))))).map_or(1.0, |(lo, hi)| (hi - lo).max_element());
    let children = |rig: &Rig, i: usize| -> Vec<Vec3> { rig.bones.iter().filter(|b| b.parent == Some(i)).map(|b| b.head - rig.bones[i].head).filter(|d| d.length() > size * 1e-3).collect() };
    // Most programs point one axis of every bone along it (Blender: Y, Maya: X). Find out which
    // by seeing along which axis the bones' children lie.
    let axes = |i: usize| -> [Vec3; 6] {
        let m = nodes[i].1.matrix3;
        let (x, y, z) = (m.x_axis.as_vec3().normalize_or(Vec3::X), m.y_axis.as_vec3().normalize_or(Vec3::Y), m.z_axis.as_vec3().normalize_or(Vec3::Z));
        [x, -x, y, -y, z, -z]
    };
    let with_children: Vec<usize> = (0..rig.bones.len()).filter(|&i| !children(&rig, i).is_empty()).collect();
    let along = (0..6).map(|a| (a, with_children.iter().filter(|&&i| children(&rig, i).iter().any(|d| d.normalize().dot(axes(i)[a]) > 0.98)).count()))
        .max_by_key(|&(_, score)| score).filter(|&(_, score)| score > 0 && score * 2 >= with_children.len()).map(|(a, _)| a);
    for i in 0..rig.bones.len() {
        let head = rig.bones[i].head;
        // A file written by this editor says where the tail was.
        let own = chain[i].element.props.find_prop("PixelMeshTail").map(|p| Vec3::new(p.value_vec4.x as f32, p.value_vec4.y as f32, p.value_vec4.z as f32)).filter(|t| t.length() > 1e-6);
        let kids = children(&rig, i);
        let parent_length = rig.bones[i].parent.map(|p| rig.bones[p].head.distance(rig.bones[p].tail)).filter(|l| *l > size * 1e-3);
        let guess = match along {
            Some(a) => {
                // Along the bone's own axis, as far as the child that lies on it (or as far as the children reach).
                let dir = axes(i)[a];
                let reach = kids.iter().filter(|d| d.normalize().dot(dir) > 0.98).map(|d| d.length()).next()
                    .or(kids.iter().map(|d| d.dot(dir)).filter(|l| *l > size * 1e-3).reduce(f32::max))
                    .or(parent_length.map(|l| l * 0.6))
                    .unwrap_or(size * 0.2);
                dir * reach
            }
            // No convention to go by: towards the first child, or on from the parent.
            None => kids.first().copied().unwrap_or_else(|| match rig.bones[i].parent.map(|p| head - rig.bones[p].head).filter(|d| d.length() > size * 1e-3) {
                Some(d) => d * 0.6,
                None => Vec3::Y * size * 0.2,
            }),
        };
        rig.bones[i].tail = head + own.unwrap_or(guess);
    }
    // Weights, for the vertices that were kept.
    rig.weights = kept.iter().map(|&v| {
        let Some(sv) = skin.vertices.get(v) else { return Vec::new() };
        let mut influences: Vec<(u32, f32)> = Vec::new();
        for w in (sv.weight_begin..sv.weight_begin + sv.num_weights).filter_map(|i| skin.weights.get(i as usize)) {
            let bone = skin.clusters.get(w.cluster_index as usize).and_then(|c| c.bone_node.as_ref()).and_then(|b| index_of(b.element.typed_id as usize));
            if let (Some(bone), true) = (bone, w.weight > 1e-4) {
                influences.push((bone as u32, w.weight as f32));
            }
        }
        influences.sort_by(|a, b| b.1.total_cmp(&a.1));
        influences.truncate(4);
        let total: f32 = influences.iter().map(|w| w.1).sum();
        influences.iter_mut().for_each(|w| w.1 /= total.max(1e-6));
        influences
    }).collect();
    Some(Skeleton { rig, nodes })
}

/// Every animation in the file, converted for each skeleton: (object index, its clips).
fn read_clips(scene: &ufbx::Scene, skeletons: &[(usize, Skeleton)]) -> Vec<(usize, Vec<Clip>)> {
    let fps = Some(scene.settings.frames_per_second).filter(|f| (1.0..=240.0).contains(f)).unwrap_or(24.0);
    let mut out: Vec<(usize, Vec<Clip>)> = skeletons.iter().map(|(object, _)| (*object, Vec::new())).collect();
    for stack in scene.anim_stacks.iter() {
        let frames = (((stack.time_end - stack.time_begin) * fps).round() as i32).clamp(1, 5000);
        // "Armature|Walk" (Blender) and "Take 001" style names: keep the part that names the animation.
        let full = stack.element.name.to_string();
        let name = full.rsplit('|').next().filter(|n| !n.is_empty()).unwrap_or("Clip").to_string();
        let mut clips: Vec<Clip> = skeletons.iter().map(|(_, s)| Clip { name: name.clone(), length: frames, fps: fps as f32, tracks: vec![Vec::new(); s.rig.bones.len()] }).collect();
        for frame in 0..=frames {
            let time = stack.time_begin + frame as f64 / fps;
            let Ok(posed) = ufbx::evaluate_scene(scene, &stack.anim, time, ufbx::EvaluateOpts::default()) else { continue };
            for ((_, skeleton), clip) in skeletons.iter().zip(&mut clips) {
                let rig = &skeleton.rig;
                // Where the editor's own bone frames must stand to move the mesh as the file does.
                let mut world: Vec<DAffine3> = Vec::with_capacity(rig.bones.len());
                for (i, &(node, bind)) in skeleton.nodes.iter().enumerate() {
                    let now = posed.nodes.get(node).map_or(bind, |n| affine(&n.node_to_world));
                    let head = rig.bones[i].head.as_dvec3();
                    let frame_world = now * bind.inverse() * DAffine3::from_translation(head);
                    let local = match rig.bones[i].parent {
                        Some(p) => (world[p] * DAffine3::from_translation(head - rig.bones[p].head.as_dvec3())).inverse() * frame_world,
                        None => DAffine3::from_translation(-head) * frame_world,
                    };
                    world.push(frame_world);
                    let (scale, rot, pos) = local.to_scale_rotation_translation();
                    let pose = Pose { pos: pos.as_vec3(), rot: rot.as_quat().normalize(), scale: scale.as_vec3() };
                    clip.tracks[i].push(crate::rig::Key { frame, pose, ease: Ease::Linear });
                }
            }
        }
        for (clip, (_, clips_out)) in clips.into_iter().zip(&mut out) {
            let mut clip = clip;
            for track in &mut clip.tracks {
                thin_keys(track);
            }
            if clip.tracks.iter().any(|t| !t.is_empty()) {
                clips_out.push(clip);
            }
        }
    }
    out
}

fn same_pose(a: &Pose, b: &Pose) -> bool {
    a.pos.abs_diff_eq(b.pos, 2e-4) && a.scale.abs_diff_eq(b.scale, 2e-4) && a.rot.dot(b.rot).abs() > 1.0 - 2e-7
}

/// Drop the keys a straight blend between their neighbours gives anyway, and a track that never leaves rest.
fn thin_keys(keys: &mut Vec<crate::rig::Key>) {
    if keys.iter().all(|k| same_pose(&k.pose, &Pose::REST)) {
        keys.clear();
        return;
    }
    let all = std::mem::take(keys);
    let mut kept: Vec<crate::rig::Key> = Vec::new();
    for (i, key) in all.iter().enumerate() {
        let needed = match (kept.last(), all.get(i + 1)) {
            (Some(prev), Some(next)) => {
                let t = (key.frame - prev.frame) as f32 / (next.frame - prev.frame).max(1) as f32;
                let between = Pose { pos: prev.pose.pos.lerp(next.pose.pos, t), rot: prev.pose.rot.slerp(next.pose.rot, t), scale: prev.pose.scale.lerp(next.pose.scale, t) };
                !same_pose(&between, &key.pose)
            }
            _ => true,
        };
        if needed {
            kept.push(key.clone());
        }
    }
    *keys = kept;
}

fn texture_of(material: &ufbx::Material, base_dir: &Path) -> Option<ImportedTexture> {
    let tex = material.fbx.diffuse_color.texture.as_ref().or(material.pbr.base_color.texture.as_ref())?;
    // Prefer a path that actually exists: as written, relative to the FBX, or just the file name next to it.
    let names = [tex.filename.to_string(), tex.relative_filename.to_string(), tex.absolute_filename.to_string()];
    let mut candidates: Vec<PathBuf> = Vec::new();
    for n in names.iter().filter(|n| !n.is_empty()) {
        // FBX files written on Windows use backslashes.
        let p = PathBuf::from(n.replace('\\', "/"));
        candidates.push(if p.is_absolute() { p.clone() } else { base_dir.join(&p) });
        if let Some(file) = p.file_name() {
            candidates.push(base_dir.join(file));
        }
    }
    let embedded = (!tex.content.is_empty()).then(|| tex.content.to_vec());
    let path = candidates.iter().find(|p| p.is_file()).or(candidates.last()).cloned()?;
    Some(ImportedTexture { path, embedded })
}
