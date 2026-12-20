//! Convert linear source RGB to linear Rec.2020, adapting the source white to D65.
use glam::{DMat3, DVec3, Mat3};
use smithay::wayland::color::management::{Chromaticities, Primaries, PrimariesOption};

fn rgb_xyz(c: Chromaticities) -> Option<(DMat3, DVec3)> {
    let xyz = |(x, y): (i32, i32)| {
        let x = f64::from(x) / 1e6;
        let y = f64::from(y) / 1e6;
        DVec3::new(x, y, 1. - x - y)
    };
    let basis = DMat3::from_cols(xyz(c.red), xyz(c.green), xyz(c.blue));
    let white = xyz(c.white);
    if basis.determinant().abs() < 1e-8 || white.y <= 0. {
        return None;
    }
    let white = white / white.y;
    let weights = basis.inverse() * white;
    if weights.min_element() <= 0. {
        return None;
    }
    Some((basis * DMat3::from_diagonal(weights), white))
}

pub fn to_rec2020(p: PrimariesOption) -> Option<Mat3> {
    let (source, white) = rgb_xyz(Chromaticities::from_option(p)?)?;
    let (dest, d65) = rgb_xyz(Chromaticities::from_named(Primaries::Bt2020))?;
    let bradford = DMat3::from_cols_array(&[
        0.8951, -0.7502, 0.0389, 0.2664, 1.7135, -0.0685, -0.1614, 0.0367, 1.0296,
    ]);
    let cone = bradford * white;
    if cone.min_element() < 1e-6 {
        return None;
    }
    let adapt = bradford.inverse() * DMat3::from_diagonal((bradford * d65) / cone) * bradford;
    let m = (dest.inverse() * adapt * source).as_mat3();
    (m.is_finite() && m.to_cols_array().iter().all(|v| v.abs() < 64.)).then_some(m)
}

#[test]
fn primary_vectors() {
    use glam::Vec3;
    let matrix = |named| {
        to_rec2020(PrimariesOption {
            named: Some(named),
            values: None,
        })
        .unwrap()
    };
    assert!(matrix(Primaries::Srgb)
        .x_axis
        .abs_diff_eq(Vec3::new(0.627404, 0.069097, 0.016391), 1e-5));
    assert!(matrix(Primaries::DisplayP3)
        .x_axis
        .abs_diff_eq(Vec3::new(0.753833, 0.045744, -0.001210), 1e-5));
    assert!((matrix(Primaries::DciP3) * Vec3::ONE).abs_diff_eq(Vec3::ONE, 1e-5));
    let mut c = Chromaticities::from_named(Primaries::Bt2020);
    c.blue = c.red;
    assert!(to_rec2020(PrimariesOption {
        named: None,
        values: Some(c)
    })
    .is_none());
}
