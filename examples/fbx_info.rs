//! Print what an FBX file holds, as read by the ufbx parser:
//! `cargo run --example fbx_info -- model.fbx`
//! Useful for checking an export without opening Unity or Blender.

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: fbx_info <file.fbx>");
        std::process::exit(2);
    };
    let scene = match ufbx::load_file(&path, ufbx::LoadOpts::default()) {
        Ok(scene) => scene,
        Err(e) => {
            eprintln!("could not read {path}: {}", e.description);
            std::process::exit(1);
        }
    };
    println!("meshes: {}", scene.meshes.len());
    for mesh in &scene.meshes {
        println!("  {} vertices, {} faces, {} skin(s)", mesh.num_vertices, mesh.num_faces, mesh.skin_deformers.len());
    }
    println!("bones: {}", scene.bones.len());
    for node in scene.nodes.iter().filter(|n| n.bone.is_some()) {
        let parent = node.parent.as_ref().filter(|p| !p.is_root).map_or("-".to_string(), |p| p.element.name.to_string());
        let t = node.local_transform.translation;
        println!("  {} (parent {parent}) at {:.3}, {:.3}, {:.3}", node.element.name, t.x, t.y, t.z);
    }
    for skin in &scene.skin_deformers {
        println!("skin: {} clusters, up to {} bones per vertex", skin.clusters.len(), skin.max_weights_per_vertex);
    }
    println!("animation clips: {}", scene.anim_stacks.len());
    for stack in &scene.anim_stacks {
        println!("  {} ({:.2} s)", stack.element.name, stack.time_end - stack.time_begin);
        for node in scene.nodes.iter().filter(|n| n.bone.is_some()) {
            let (a, b) = (node.evaluate_transform(&stack.anim, stack.time_begin), node.evaluate_transform(&stack.anim, stack.time_end));
            let turned = (a.rotation.x * b.rotation.x + a.rotation.y * b.rotation.y + a.rotation.z * b.rotation.z + a.rotation.w * b.rotation.w).abs().min(1.0).acos().to_degrees() * 2.0;
            println!("    {}: turns {turned:.1} degrees from start to end", node.element.name);
        }
    }
}
