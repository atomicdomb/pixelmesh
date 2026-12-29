//! A rigged, animated object exported with our writer and read back with ufbx.

use glam::{Quat, Vec3};
use pixelmesh::fbx::{export_bytes, FbxObject, FbxOptions};
use pixelmesh::mesh::Mesh;
use pixelmesh::rig::{Clip, Ease, Pose, Rig};

/// A box two units tall with a two-bone "arm" inside it, bent at the elbow in a clip.
fn rigged() -> (Mesh, Rig) {
    let mut mesh = Mesh::cube().translated(Vec3::new(0.0, 0.5, 0.0));
    mesh.append(&Mesh::cube().translated(Vec3::new(0.0, 1.5, 0.0)));
    let mut rig = Rig::default();
    let upper = rig.add_bone("Upper", None, Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.0, 1.0, 0.0));
    let lower = rig.add_bone("Lower", Some(upper), Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.0, 2.0, 0.0));
    rig.auto_weights(&mesh, 2);
    let mut clip = Clip::new("Bend", rig.bones.len());
    clip.length = 10;
    clip.fps = 10.0;
    clip.set_key(lower, 0, Pose::REST, Some(Ease::Linear));
    clip.set_key(lower, 10, Pose { rot: Quat::from_rotation_z(90f32.to_radians()), ..Pose::REST }, None);
    clip.set_key(upper, 0, Pose::REST, Some(Ease::Step));
    clip.set_key(upper, 5, Pose { pos: Vec3::new(0.0, 0.5, 0.0), ..Pose::REST }, None);
    rig.clips.push(clip);
    rig.clips.push(Clip::new("Idle", rig.bones.len()));
    (mesh, rig)
}

fn load(bytes: &[u8]) -> ufbx::SceneRoot {
    let opts = ufbx::LoadOpts { strict: true, ..Default::default() };
    ufbx::load_memory(bytes, opts).expect("ufbx failed to parse the exported file")
}

#[test]
fn skeleton_skin_and_animation_survive() {
    let (mesh, rig) = rigged();
    let object = FbxObject { name: "Arm", mesh: &mesh, origin: Vec3::new(3.0, 0.0, 0.0), rotation: Vec3::new(0.0, 45.0, 0.0), rig: Some(&rig) };
    let bytes = export_bytes(&[object], &FbxOptions { material_name: "Mat", texture: None, scale: 1.0 });
    let scene = load(&bytes);

    // ---- skeleton
    assert_eq!(scene.bones.len(), 2);
    let node = |name: &str| scene.nodes.iter().find(|n| n.element.name.as_ref() == name).unwrap_or_else(|| panic!("no node {name}"));
    let (upper, lower) = (node("Upper"), node("Lower"));
    assert!(upper.bone.is_some() && lower.bone.is_some());
    assert_eq!(lower.parent.as_ref().unwrap().element.name.as_ref(), "Upper");
    assert!(upper.parent.as_ref().unwrap().is_root);
    let t = lower.local_transform.translation;
    assert!((t.x.abs() + (t.y - 1.0).abs() + t.z.abs()) < 1e-6, "{t:?}");
    // A rigged mesh is written in place: no object transform to fight the bones.
    let mesh_node = node("Arm");
    let mt = mesh_node.local_transform.translation;
    assert!(mt.x.abs() + mt.y.abs() + mt.z.abs() < 1e-9);

    // ---- skin
    assert_eq!(scene.skin_deformers.len(), 1);
    let skin = &scene.skin_deformers[0];
    assert_eq!(skin.clusters.len(), 2);
    assert_eq!(scene.meshes[0].skin_deformers.len(), 1);
    assert_eq!(skin.vertices.len(), mesh.positions.len());
    for (v, sv) in skin.vertices.iter().enumerate() {
        let weights: Vec<ufbx::SkinWeight> = (sv.weight_begin..sv.weight_begin + sv.num_weights).map(|i| skin.weights[i as usize]).collect();
        let total: f64 = weights.iter().map(|w| w.weight).sum();
        assert!((total - 1.0).abs() < 1e-5, "vertex {v} weights add to {total}");
        for w in &weights {
            let bone = skin.clusters[w.cluster_index as usize].bone_node.as_ref().unwrap().element.name.to_string();
            let ours = rig.weight_of(v, rig.bones.iter().position(|b| b.name == bone).unwrap());
            assert!((w.weight as f32 - ours).abs() < 1e-5, "vertex {v} on {bone}: {} vs {ours}", w.weight);
        }
    }
    // The bind matrices put each bone at its head.
    let lower_cluster = skin.clusters.iter().find(|c| c.bone_node.as_ref().unwrap().element.name.as_ref() == "Lower").unwrap();
    assert!((lower_cluster.bind_to_world.m13 - 1.0).abs() < 1e-6, "{:?}", lower_cluster.bind_to_world);
    assert_eq!(scene.poses.len(), 1);
    assert!(scene.poses[0].is_bind_pose);

    // ---- animation
    assert_eq!(scene.anim_stacks.len(), 2);
    let stack = scene.anim_stacks.iter().find(|s| s.element.name.as_ref() == "Bend").unwrap();
    assert!((stack.time_end - 1.0).abs() < 1e-6, "{}", stack.time_end);
    // Half way through, the elbow has turned 45 degrees about Z.
    let half = lower.evaluate_transform(&stack.anim, 0.5);
    let q = Quat::from_xyzw(half.rotation.x as f32, half.rotation.y as f32, half.rotation.z as f32, half.rotation.w as f32);
    assert!(q.dot(Quat::from_rotation_z(45f32.to_radians())).abs() > 0.9999, "{q:?}");
    let end = lower.evaluate_transform(&stack.anim, 1.0);
    let q = Quat::from_xyzw(end.rotation.x as f32, end.rotation.y as f32, end.rotation.z as f32, end.rotation.w as f32);
    assert!(q.dot(Quat::from_rotation_z(90f32.to_radians())).abs() > 0.9999);
    // The stepped key on the upper bone holds at rest, then jumps at frame 5.
    assert!(upper.evaluate_transform(&stack.anim, 0.4).translation.y.abs() < 1e-6);
    assert!((upper.evaluate_transform(&stack.anim, 0.5).translation.y - 0.5).abs() < 1e-6);
    // Its child keeps its offset from the parent throughout.
    assert!((half.translation.y - 1.0).abs() < 1e-6);
}

#[test]
fn unrigged_objects_are_untouched_and_unweighted_vertices_follow_the_root() {
    let (mesh, mut rig) = rigged();
    rig.weights[0].clear();
    let plain = Mesh::cube();
    let objects = [
        FbxObject { name: "Arm", mesh: &mesh, origin: Vec3::ZERO, rotation: Vec3::ZERO, rig: Some(&rig) },
        FbxObject { name: "Crate", mesh: &plain, origin: Vec3::new(2.0, 0.0, 0.0), rotation: Vec3::ZERO, rig: None },
    ];
    let scene = load(&export_bytes(&objects, &FbxOptions { material_name: "Mat", texture: None, scale: 1.0 }));
    assert_eq!(scene.meshes.len(), 2);
    assert_eq!(scene.skin_deformers.len(), 1);
    let skin = &scene.skin_deformers[0];
    let sv = skin.vertices[0];
    assert_eq!(sv.num_weights, 1);
    let w = skin.weights[sv.weight_begin as usize];
    assert_eq!(skin.clusters[w.cluster_index as usize].bone_node.as_ref().unwrap().element.name.as_ref(), "Upper");
    let crate_node = scene.nodes.iter().find(|n| n.element.name.as_ref() == "Crate").unwrap();
    assert!((crate_node.local_transform.translation.x - 2.0).abs() < 1e-9);
}

#[test]
fn our_own_export_imports_back_with_rig_and_animation() {
    let (mesh, rig) = rigged();
    let object = FbxObject { name: "Arm", mesh: &mesh, origin: Vec3::ZERO, rotation: Vec3::ZERO, rig: Some(&rig) };
    let bytes = export_bytes(&[object], &FbxOptions { material_name: "Mat", texture: None, scale: 1.0 });
    let imported = pixelmesh::fbx_import::import_bytes(&bytes, std::path::Path::new(".")).unwrap();
    let back = &imported.objects[0];
    assert_eq!(back.rig.bones.iter().map(|b| (b.name.as_str(), b.parent)).collect::<Vec<_>>(), vec![("Upper", None), ("Lower", Some(0))]);
    assert!(back.rig.bones[1].head.distance(Vec3::Y) < 1e-5);
    // The file remembers where each bone ended.
    assert!(back.rig.bones[0].tail.distance(Vec3::Y) < 1e-5);
    assert!(back.rig.bones[1].tail.distance(Vec3::Y * 2.0) < 1e-5);
    assert_eq!(back.rig.weights.len(), back.mesh.positions.len());
    // Only the clip with keys comes back, and the mesh moves the same way on every frame.
    assert_eq!(back.rig.clips.len(), 1);
    let (ours, theirs) = (&rig.clips[0], &back.rig.clips[0]);
    assert_eq!((theirs.name.as_str(), theirs.length, theirs.fps), ("Bend", 10, 10.0));
    for frame in 0..=10 {
        let expect = rig.skinned(&mesh, &ours.pose_at(frame as f32));
        let got = back.rig.skinned(&back.mesh, &theirs.pose_at(frame as f32));
        // Vertices come back in the order they were written (the two boxes share positions where
        // they meet, so matching by place would not tell them apart).
        assert_eq!(back.mesh.positions.len(), mesh.positions.len());
        for v in 0..mesh.positions.len() {
            assert!(got[v].distance(expect[v]) < 1e-4, "frame {frame} vertex {v}: {} vs {}", got[v], expect[v]);
        }
    }
    // Baked frame by frame in the file, but straight runs are thinned back to their end keys.
    assert!(theirs.tracks[1].len() <= 3, "{} keys", theirs.tracks[1].len());
}

/// A character made in Blender: bones with their own orientations and roll, an armature object
/// that is itself moved and turned, automatic weights, and a clip that moves and turns every
/// bone. The fixture's JSON holds the vertex positions Blender computed on a few frames.
#[test]
fn blender_rig_deforms_here_as_it_does_in_blender() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let imported = pixelmesh::fbx_import::import_file(&dir.join("blender_rig.fbx")).unwrap();
    let expected: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("blender_rig.json")).unwrap()).unwrap();
    let point = |v: &serde_json::Value| Vec3::new(v[0].as_f64().unwrap() as f32, v[1].as_f64().unwrap() as f32, v[2].as_f64().unwrap() as f32);
    let body = imported.objects.iter().find(|o| !o.rig.is_empty()).expect("no rigged object");
    let rig = &body.rig;
    assert_eq!(rig.bones.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), vec!["Hips", "Chest", "Arm.L", "Hand.L"]);
    assert_eq!(rig.bones.iter().map(|b| b.parent).collect::<Vec<_>>(), vec![None, Some(0), Some(1), Some(2)]);
    for b in &rig.bones {
        assert!(b.head.distance(point(&expected["bones"][&b.name])) < 1e-3, "{} head {}", b.name, b.head);
        assert!(b.head.distance(b.tail) > 0.05);
    }
    // Blender points bones along their own Y axis: the chest stands upright although its only
    // child is the arm off to one side, and the arm runs out along the arm.
    let dir = |name: &str| rig.bones.iter().find(|b| b.name == name).map(|b| (b.tail - b.head).normalize()).unwrap();
    assert!(dir("Chest").dot(Vec3::Y) > 0.99, "{}", dir("Chest"));
    assert!(dir("Arm.L").dot(dir("Hips")).abs() < 0.2);
    assert_eq!(rig.unweighted(body.mesh.positions.len()), 0);
    assert_eq!(rig.clips.len(), 1);
    let clip = &rig.clips[0];
    assert_eq!((clip.length, clip.fps), (23, 24.0));
    let rest: Vec<Vec3> = expected["rest"].as_array().unwrap().iter().map(point).collect();
    let source: Vec<usize> = body.mesh.positions.iter().map(|p| {
        let (i, d) = rest.iter().enumerate().map(|(i, q)| (i, q.distance(*p))).min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        assert!(d < 1e-3, "no Blender vertex at {p}");
        i
    }).collect();
    let mut moved = 0.0f32;
    for (frame, positions) in expected["frames"].as_object().unwrap() {
        let positions: Vec<Vec3> = positions.as_array().unwrap().iter().map(point).collect();
        let got = rig.skinned(&body.mesh, &clip.pose_at(frame.parse::<f32>().unwrap()));
        for (v, &s) in source.iter().enumerate() {
            assert!(got[v].distance(positions[s]) < 2e-3, "frame {frame} vertex {v}: {} here, {} in Blender", got[v], positions[s]);
            moved = moved.max(positions[s].distance(rest[s]));
        }
    }
    assert!(moved > 0.5, "the fixture should actually move ({moved})");
}
