//! Workspace rings in a common camera space. Each output owns one ring;
//! full-workspace textures share a content scale and one camera projection.
use std::f64::consts::{PI, TAU};

use crate::render_helpers::panel_quad::ProjectedQuad;

#[derive(Debug, Clone, Copy)]
pub struct Face {
    pub quad: ProjectedQuad,
    /// Camera depth, increasing away from the viewer (render near-first).
    pub depth: f64,
    pub dim: f32,
    pub opacity: f32,
}

/// Signed slots in physical (x, y) order, with the host at zero.
pub fn ring_positions(positions: &[(i32, i32)], host_idx: usize) -> Vec<f64> {
    let mut order: Vec<usize> = (0..positions.len()).collect();
    order.sort_by_key(|&i| positions[i]);

    let host_sorted_idx = order.iter().position(|&i| i == host_idx).unwrap();

    let mut ring = vec![0.0; positions.len()];
    for (sorted_idx, &orig_idx) in order.iter().enumerate() {
        let delta = sorted_idx as f64 - host_sorted_idx as f64;
        ring[orig_idx] = delta;
    }
    ring
}

/// Equivalent periodic slot closest to an unwrapped animated position.
pub fn nearest_slot(slot: f64, position: f64, count: usize) -> f64 {
    if count == 0 {
        return slot;
    }
    let period = count as f64;
    slot + ((position - slot) / period).round() * period
}

pub fn same_slot(a: f64, b: f64, count: usize) -> bool {
    count > 0 && (nearest_slot(a, b, count) - b).abs() < 1e-6
}

pub const DEFAULT_ELEVATION: f64 = 20. * PI / 180.;
pub const MAX_ELEVATION: f64 = 80. * PI / 180.;

/// Project separated workspace cards around a horizontal ring. Cards face
/// forward with bounded yaw; the camera rotates every corner in the same 3D space.
/// Fit a rotation-independent envelope to avoid camera pumping during a turn.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn project_ring_face(
    host: (f64, f64),
    source: (f64, f64),
    count: usize,
    slot: f64,
    rotation: f64,
    zoom: f64,
    elevation: f64,
) -> Option<Face> {
    project_ring_face_spacing(
        host,
        source,
        count,
        slot,
        rotation,
        zoom,
        elevation,
        (1., 1.),
    )
}

#[allow(clippy::too_many_arguments)]
fn project_ring_face_spacing(
    host: (f64, f64),
    source: (f64, f64),
    count: usize,
    slot: f64,
    rotation: f64,
    zoom: f64,
    elevation: f64,
    spread: (f64, f64),
) -> Option<Face> {
    let (width, height) = host;
    let (sw, sh) = source;
    if count == 0
        || [width, height, sw, sh, zoom]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.)
        || [slot, rotation, elevation].iter().any(|v| !v.is_finite())
    {
        return None;
    }
    let theta = if count == 1 {
        0.
    } else {
        TAU * (nearest_slot(slot, rotation, count) - rotation) / count as f64
    };
    let fit = (width / sw).min(height / sh);
    let hw = sw * fit / 2.;
    let hh = sh * fit / 2.;
    let spacing = if count == 1 {
        0.
    } else {
        1.35 / (2. * (PI / count as f64).sin())
    };
    let rx = 2. * hw * spacing * spread.0;
    let rz = 2. * hh * spacing * 1.25 * spread.1;
    let (se, ce) = elevation.clamp(-MAX_ELEVATION, MAX_ELEVATION).sin_cos();
    let max_yaw = 0.45_f64;
    let (sy, cy) = (max_yaw * theta.sin()).sin_cos();
    let focal = (2. * hw).max(2. * hh) * (3. + spacing);
    let center_x = rx * theta.sin();
    let center_z = rz * (1. - theta.cos());
    let depth = ce * center_z;
    // Bound the whole orbit, independently of its rotation. Apply the same
    // camera to this envelope as to the cards, including their vertical extent.
    let z_margin = hw * max_yaw.sin();
    let mut qmin = f64::INFINITY;
    let mut top = f64::INFINITY;
    let mut bottom = f64::NEG_INFINITY;
    for y in [-hh, hh] {
        for z in [-z_margin, 2. * rz + z_margin] {
            let q = focal + se * y + ce * z;
            if q <= focal * 1e-4 {
                return None;
            }
            qmin = qmin.min(q);
            let py = focal * (ce * y - se * z) / q;
            top = top.min(py);
            bottom = bottom.max(py);
        }
    }
    let extent_x = (rx + hw) * focal / qmin;
    let scene_fit = (width * 0.92 / (2. * extent_x)).min(height * 0.88 / (bottom - top));
    let (scene_scale, center_y_offset) = if count == 1 {
        (zoom, 0.)
    } else {
        (scene_fit * zoom / 0.5, (top + bottom) / 2.)
    };
    let mut corners = [[0.; 2]; 4];
    for (i, (x, y)) in [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)]
        .into_iter()
        .enumerate()
    {
        let z = center_z + sy * x;
        let py = ce * y - se * z;
        let q = focal + se * y + ce * z;
        if !q.is_finite() || q <= focal * 1e-4 {
            return None;
        }
        corners[i] = [
            width / 2. + focal * (center_x + cy * x) / q * scene_scale,
            height / 2. + (focal * py / q - center_y_offset) * scene_scale,
        ];
    }
    Some(Face {
        quad: ProjectedQuad::new(corners)?,
        depth,
        dim: (1. - 0.12 * (1. - theta.cos()) / 2.) as f32,
        opacity: 1.,
    })
}

/// Morph a workspace's ordinary overview rectangle into its output's ring.
/// Camera zoom scales the scene once, independently of workspace texture resolution.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn project_workspace_face(
    host: (f64, f64),
    source: (f64, f64),
    count: usize,
    slot: f64,
    rotation: f64,
    zoom: f64,
    reveal: f64,
    elevation: f64,
    offset: (f64, f64),
    flat: [[f64; 2]; 4],
) -> Option<Face> {
    project_workspace_strip(
        host,
        source,
        source,
        (1., 1.),
        count,
        slot,
        rotation,
        zoom,
        reveal,
        elevation,
        offset,
        flat,
    )
}

/// Use a common ring canvas so short and long workspaces keep the same window
/// scale. Only the actual workspace rectangle is submitted, without letterboxing.
#[allow(clippy::too_many_arguments)]
pub fn project_workspace_strip(
    host: (f64, f64),
    source: (f64, f64),
    content_size: (f64, f64),
    spread: (f64, f64),
    count: usize,
    slot: f64,
    rotation: f64,
    zoom: f64,
    reveal: f64,
    elevation: f64,
    offset: (f64, f64),
    flat: [[f64; 2]; 4],
) -> Option<Face> {
    if [reveal, offset.0, offset.1].iter().any(|v| !v.is_finite()) {
        return None;
    }
    let reveal = reveal.clamp(0., 1.);
    let face =
        project_ring_face_spacing(host, source, count, slot, rotation, zoom, elevation, spread)?;
    let quad = face
        .quad
        .centered_subquad(content_size.0 / source.0, content_size.1 / source.1)?;
    let mut corners = flat;
    for (i, corner) in corners.iter_mut().enumerate() {
        let projected = quad.corners[i];
        for axis in 0..2 {
            corner[axis] += (projected[axis] - corner[axis]) * reveal;
        }
    }
    for corner in &mut corners {
        corner[0] += offset.0;
        corner[1] += offset.1;
    }
    let quad = ProjectedQuad::new(corners)?;
    let (x, y, w, h) = quad.bounds;
    if x >= host.0 || y >= host.1 || x + w <= 0. || y + h <= 0. {
        return None;
    }
    Some(Face {
        quad,
        depth: face.depth,
        dim: 1. + (face.dim - 1.) * reveal as f32,
        opacity: 1.,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_helpers::panel_quad::unit_to_quad_homography;

    #[test]
    fn physical_order_and_periodic_direction() {
        assert_eq!(
            ring_positions(&[(0, 0), (-1920, 0), (1920, 0), (0, -1080)], 0),
            vec![0., -2., 1., -1.]
        );
        assert_eq!(nearest_slot(0., 2.8, 3), 3.);
        assert_eq!(nearest_slot(2., -0.2, 3), -1.);
        assert!(same_slot(-1., 2., 3));
    }

    #[test]
    fn cards_project_and_pick_through_rotation_and_camera_tilt() {
        for source in [(1200., 800.), (800., 1200.)] {
            for count in [1, 2, 3, 4, 8, 16] {
                for step in 0..=20 {
                    let rotation = step as f64 / 20.;
                    for elevation in [-MAX_ELEVATION, -0.8, 0., 0.8, MAX_ELEVATION] {
                        let mut faces: Vec<_> = (0..count)
                            .map(|slot| {
                                project_ring_face(
                                    (1200., 800.),
                                    source,
                                    count,
                                    slot as f64,
                                    rotation,
                                    0.5,
                                    elevation,
                                )
                                .unwrap()
                            })
                            .collect();
                        faces.sort_by(|a, b| a.depth.total_cmp(&b.depth));
                        for (i, face) in faces.iter().enumerate() {
                            let (x, y, w, h) = face.quad.bounds;
                            assert!(x >= 0. && y >= 0. && x + w <= 1200. && y + h <= 800.);
                            let h = unit_to_quad_homography(&face.quad.corners).unwrap();
                            let mut visible = 0;
                            for row in 1..20 {
                                for col in 1..20 {
                                    let (u, v) = (col as f64 / 20., row as f64 / 20.);
                                    let q = h[2][0] * u + h[2][1] * v + h[2][2];
                                    let p = (
                                        (h[0][0] * u + h[0][1] * v + h[0][2]) / q,
                                        (h[1][0] * u + h[1][1] * v + h[1][2]) / q,
                                    );
                                    let actual = face.quad.uv(p).unwrap();
                                    assert!(
                                        (actual.0 - u).abs() < 1e-5 && (actual.1 - v).abs() < 1e-5
                                    );
                                    if !faces[..i].iter().any(|near| near.quad.uv(p).is_some()) {
                                        visible += 1;
                                    }
                                }
                            }
                            if elevation.abs() >= 0.8 {
                                assert!(visible > 0, "card {i}/{count}, rotation {rotation}, elevation {elevation}: no exposed samples");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wrap_and_reveal_are_continuous() {
        let flat = [[300., 200.], [900., 200.], [900., 600.], [300., 600.]];
        for count in [1, 2, 3, 7] {
            for slot in 0..count {
                let a = project_ring_face(
                    (1200., 800.),
                    (1200., 800.),
                    count,
                    slot as f64,
                    0.4,
                    0.5,
                    0.2,
                )
                .unwrap();
                let b = project_ring_face(
                    (1200., 800.),
                    (1200., 800.),
                    count,
                    slot as f64,
                    count as f64 + 0.4,
                    0.5,
                    0.2,
                )
                .unwrap();
                for (a, b) in a
                    .quad
                    .corners
                    .iter()
                    .flatten()
                    .zip(b.quad.corners.iter().flatten())
                {
                    assert!((a - b).abs() < 1e-8);
                }
                let a = project_workspace_face(
                    (1200., 800.),
                    (1200., 800.),
                    count,
                    slot as f64,
                    0.,
                    0.5,
                    0.,
                    0.6,
                    (0., 0.),
                    flat,
                )
                .unwrap();
                let b = project_workspace_face(
                    (1200., 800.),
                    (1200., 800.),
                    count,
                    slot as f64,
                    0.,
                    0.5,
                    1e-8,
                    0.6,
                    (0., 0.),
                    flat,
                )
                .unwrap();
                assert_eq!(a.quad.corners, flat);
                for (a, b) in a
                    .quad
                    .corners
                    .iter()
                    .flatten()
                    .zip(b.quad.corners.iter().flatten())
                {
                    assert!((a - b).abs() < 1e-4);
                }
            }
        }
    }

    #[test]
    fn camera_rotates_card_corners_and_rear_occludes_at_eye_level() {
        let project = |slot, angle| {
            project_ring_face((1200., 800.), (1200., 800.), 4, slot, 0., 0.5, angle).unwrap()
        };
        let front = project(0., 0.);
        let back = project(2., 0.);
        let center = |face: Face| {
            (
                face.quad.corners[0][0] + face.quad.corners[2][0],
                face.quad.corners[0][1] + face.quad.corners[2][1],
            )
        };
        let (x, y) = center(back);
        assert!(
            front.quad.uv((x / 2., y / 2.)).is_some(),
            "rear really sits behind the front at eye level"
        );
        for angle in [-70_f64, 70.] {
            let front = project(0., angle.to_radians());
            let back = project(2., angle.to_radians());
            let top_width = front.quad.corners[1][0] - front.quad.corners[0][0];
            let bottom_width = front.quad.corners[2][0] - front.quad.corners[3][0];
            assert!(
                (top_width - bottom_width) * angle > 0.,
                "whole plane must tilt, not billboard"
            );
            assert!(
                (center(front).1 - center(back).1) * angle > 0.,
                "camera can see above and below the orbit"
            );
            assert!(back.depth > front.depth);
        }
    }

    #[test]
    fn invalid_geometry_is_not_submitted() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(project_ring_face((100., 100.), (100., 100.), 3, 0., value, 0.5, 0.).is_none());
        }
        assert!(project_ring_face((0., 100.), (100., 100.), 3, 0., 0., 0.5, 0.).is_none());
        assert!(project_ring_face((100., 100.), (100., 100.), 0, 0., 0., 0.5, 0.).is_none());
    }
}
