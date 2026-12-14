//! Object orientation as Euler angles, in the convention FBX uses by default
//! ("XYZ" order: rotate about X first, then Y, then Z, all about fixed axes).

use glam::{EulerRot, Quat, Vec3};

/// Rotation for Euler angles given in degrees.
pub fn euler_quat(deg: Vec3) -> Quat {
    Quat::from_euler(EulerRot::ZYX, deg.z.to_radians(), deg.y.to_radians(), deg.x.to_radians())
}

/// Euler angles in degrees for a rotation, tidied so tiny errors do not show as -0.0 or 89.99999.
pub fn quat_euler(q: Quat) -> Vec3 {
    let (z, y, x) = q.normalize().to_euler(EulerRot::ZYX);
    let tidy = |r: f32| {
        let d = (r.to_degrees() * 1000.0).round() / 1000.0;
        if d == 0.0 { 0.0 } else { d }
    };
    Vec3::new(tidy(x), tidy(y), tidy(z))
}

/// How an array modifier places its copies, in the object's own axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArrayStep {
    /// Move per copy.
    pub offset: Vec3,
    /// Turn per copy, Euler degrees.
    pub rotation: Vec3,
    /// Size factor per copy (1 = unchanged).
    pub scale: Vec3,
    /// False: copy `i` is moved `i` steps, turned `i` times the angle and scaled `i` times over,
    /// each measured from the original (a straight row, a fan, a taper).
    /// True: every copy is placed from the one before it, so the step itself turns and
    /// shrinks along the way (rings, spirals, curling rows).
    pub relative: bool,
}

/// The transform that takes the original to copy `i` (0 = the original itself).
pub fn array_copy(step: &ArrayStep, i: u32) -> glam::Affine3A {
    if step.relative {
        let one = glam::Affine3A::from_scale_rotation_translation(step.scale, euler_quat(step.rotation), step.offset);
        (0..i).fold(glam::Affine3A::IDENTITY, |acc, _| one * acc)
    } else {
        let n = i as f32;
        glam::Affine3A::from_scale_rotation_translation(step.scale.powf(n), euler_quat(step.rotation * n), step.offset * n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_placement() {
        let near = |a: Vec3, b: Vec3| (a - b).length() < 1e-4;
        let p = Vec3::new(1.0, 0.0, 0.0);
        // A plain row.
        let row = ArrayStep { offset: Vec3::new(2.0, 0.0, 0.0), rotation: Vec3::ZERO, scale: Vec3::ONE, relative: false };
        assert!(near(array_copy(&row, 0).transform_point3(p), p));
        assert!(near(array_copy(&row, 3).transform_point3(p), Vec3::new(7.0, 0.0, 0.0)));
        // A fan: no offset, 90 degrees about Y per copy. Four copies come full circle.
        let fan = ArrayStep { offset: Vec3::ZERO, rotation: Vec3::new(0.0, 90.0, 0.0), scale: Vec3::ONE, relative: false };
        assert!(near(array_copy(&fan, 1).transform_point3(p), Vec3::new(0.0, 0.0, -1.0)));
        assert!(near(array_copy(&fan, 4).transform_point3(p), p));
        // A taper: each copy half the size of the last.
        let taper = ArrayStep { offset: Vec3::ZERO, rotation: Vec3::ZERO, scale: Vec3::splat(0.5), relative: false };
        assert!(near(array_copy(&taper, 2).transform_point3(p), Vec3::new(0.25, 0.0, 0.0)));
        // Relative: step 1 along X and turn 90 degrees each time walks round a square back to the start.
        let ring = ArrayStep { offset: Vec3::X, rotation: Vec3::new(0.0, 90.0, 0.0), scale: Vec3::ONE, relative: true };
        let origin = Vec3::ZERO;
        assert!(near(array_copy(&ring, 1).transform_point3(origin), Vec3::X));
        assert!(near(array_copy(&ring, 2).transform_point3(origin), Vec3::new(1.0, 0.0, -1.0)));
        assert!(near(array_copy(&ring, 4).transform_point3(origin), origin));
        // The same numbers measured from the original stay on a straight line.
        let line = ArrayStep { relative: false, ..ring };
        assert!(near(array_copy(&line, 2).transform_point3(origin), Vec3::new(2.0, 0.0, 0.0)));
    }

    #[test]
    fn euler_round_trip_and_order() {
        for deg in [Vec3::new(30.0, 0.0, 0.0), Vec3::new(10.0, 45.0, -70.0), Vec3::new(-120.0, 20.0, 170.0)] {
            let back = quat_euler(euler_quat(deg));
            assert!(euler_quat(back).angle_between(euler_quat(deg)) < 1e-3, "{deg} -> {back}");
        }
        // X is applied first: +Y turned 90 about X points to +Z, then 90 about Z leaves +Z alone.
        let v = euler_quat(Vec3::new(90.0, 0.0, 90.0)) * Vec3::Y;
        assert!(v.distance(Vec3::Z) < 1e-5, "{v}");
    }
}
