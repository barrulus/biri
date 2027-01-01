//! Barrier and zone geometry for the InputCapture session.

use smithay::utils::{Logical, Point};

use crate::backend::IpcOutputMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Zone {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BarrierSide {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PointerBarrier {
    pub(crate) id: u32,
    pub(crate) side: BarrierSide,
    pub(crate) x1: i32,
    pub(crate) y1: i32,
    pub(crate) x2: i32,
    pub(crate) y2: i32,
}

pub(super) fn zones_from_ipc_outputs(ipc_outputs: &IpcOutputMap) -> Vec<Zone> {
    let mut zones: Vec<Zone> = ipc_outputs
        .values()
        .filter_map(|output| {
            let logical = output.logical?;
            Some(Zone {
                x: logical.x,
                y: logical.y,
                width: logical.width as i32,
                height: logical.height as i32,
            })
        })
        .collect();
    zones.sort_by_key(|zone| (zone.y, zone.x));
    zones
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineAdjacency {
    None,
    Overlap,
    Contained,
    Partial,
}

fn barrier_adjacency(zone: Zone, x1: i32, y1: i32, x2: i32, y2: i32) -> LineAdjacency {
    let x_min = x1.min(x2);
    let x_max = x1.max(x2);
    let y_min = y1.min(y2);
    let y_max = y1.max(y2);

    if x1 == x2 {
        let x = x1;
        let zone_right = zone.x + zone.width;
        let zone_bottom = zone.y + zone.height - 1;
        if x < zone.x || x > zone_right {
            return LineAdjacency::None;
        }
        if y_max < zone.y || y_min > zone_bottom {
            return LineAdjacency::None;
        }
        if x == zone.x || x == zone_right {
            if y_max > zone_bottom || y_min < zone.y {
                LineAdjacency::Partial
            } else {
                LineAdjacency::Contained
            }
        } else {
            LineAdjacency::Overlap
        }
    } else if y1 == y2 {
        let y = y1;
        let zone_right = zone.x + zone.width - 1;
        let zone_bottom = zone.y + zone.height;
        if y < zone.y || y > zone_bottom {
            return LineAdjacency::None;
        }
        if x_max < zone.x || x_min > zone_right {
            return LineAdjacency::None;
        }
        if zone_bottom == y || zone.y == y {
            if x_max > zone_right || x_min < zone.x {
                LineAdjacency::Partial
            } else {
                LineAdjacency::Contained
            }
        } else {
            LineAdjacency::Overlap
        }
    } else {
        LineAdjacency::None
    }
}

pub(crate) fn check_barrier(
    zones: &[Zone],
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
) -> Result<BarrierSide, String> {
    if x1 != x2 && y1 != y2 {
        return Err("Barrier coordinates not axis aligned".to_owned());
    }
    if x1 == x2 && y1 == y2 {
        return Err("Barrier cannot be a singularity".to_owned());
    }

    let mut found: Option<(Zone, BarrierSide)> = None;
    for &zone in zones {
        match barrier_adjacency(zone, x1, y1, x2, y2) {
            LineAdjacency::None => {}
            LineAdjacency::Contained => {
                if found.is_some() {
                    return Err("Adjacent to multiple monitor edges".to_owned());
                }
                let side = if x1 == x2 {
                    if x1 == zone.x {
                        BarrierSide::Left
                    } else {
                        BarrierSide::Right
                    }
                } else if y1 == zone.y {
                    BarrierSide::Top
                } else {
                    BarrierSide::Bottom
                };
                found = Some((zone, side));
            }
            LineAdjacency::Overlap => {
                return Err("Line overlaps with monitor region".to_owned());
            }
            LineAdjacency::Partial => {
                return Err("Line partially with monitor region".to_owned());
            }
        }
    }

    found
        .map(|(_, side)| side)
        .ok_or_else(|| "Barrier is not adjacent to any monitor".to_owned())
}

pub(crate) fn barrier_hit(
    barrier: &PointerBarrier,
    old: Point<f64, Logical>,
    new: Point<f64, Logical>,
) -> bool {
    let (min_x, max_x) = (barrier.x1.min(barrier.x2), barrier.x1.max(barrier.x2));
    let (min_y, max_y) = (barrier.y1.min(barrier.y2), barrier.y1.max(barrier.y2));

    match barrier.side {
        BarrierSide::Left | BarrierSide::Right => {
            let edge = barrier.x1 as f64;
            let crossed = match barrier.side {
                BarrierSide::Left => old.x >= edge && new.x < edge,
                BarrierSide::Right => old.x < edge && new.x >= edge,
                _ => unreachable!(),
            };
            if !crossed || new.x == old.x {
                return false;
            }

            // Check the barrier at the actual crossing point along the segment, not at
            // the old or new orthogonal coordinate.
            let t = (edge - old.x) / (new.x - old.x);
            let y = old.y + (new.y - old.y) * t;
            y >= min_y as f64 && y <= max_y as f64
        }
        BarrierSide::Top | BarrierSide::Bottom => {
            let edge = barrier.y1 as f64;
            let crossed = match barrier.side {
                BarrierSide::Top => old.y >= edge && new.y < edge,
                BarrierSide::Bottom => old.y < edge && new.y >= edge,
                _ => unreachable!(),
            };
            if !crossed || new.y == old.y {
                return false;
            }

            let t = (edge - old.y) / (new.y - old.y);
            let x = old.x + (new.x - old.x) * t;
            x >= min_x as f64 && x <= max_x as f64
        }
    }
}
