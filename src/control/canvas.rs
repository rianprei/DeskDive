use super::*;

pub(super) fn changes(update: &Update) -> Option<Vec<OverlayShape>> {
    Some(match update {
        Update::SceneDelta { changes, .. } => changes.clone(),
        Update::Ready(Action::Clear) => vec![],
        Update::Ready(Action::Circle { center, radius_px }) => vec![OverlayShape::Circle {
            center: *center,
            radius_px: *radius_px,
        }],
        Update::Ready(Action::Box { bounds }) => vec![OverlayShape::Box { bounds: *bounds }],
        Update::Ready(Action::Arrow { from, to }) => vec![OverlayShape::Arrow {
            from: *from,
            to: *to,
        }],
        Update::Ready(Action::Label { at, text }) => vec![OverlayShape::Label {
            at: *at,
            text: text.clone(),
        }],
        _ => return None,
    })
}

pub(super) fn point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}

/// Preserve physical desktop positions when normalized annotations move from
/// one observation frame (for example a crop) to the canonical scene bounds.
pub(super) fn rebase(
    shapes: Vec<OverlayShape>,
    from: Rect,
    to: Rect,
) -> Result<Vec<OverlayShape>, ControlError> {
    if from == to {
        return Ok(shapes);
    }
    let point = |point: NormPoint| -> Result<NormPoint, DesktopError> {
        let (x, y) = point.to_pixel(from)?;
        NormPoint::from_pixel(to, x, y)
    };
    shapes
        .into_iter()
        .map(|shape| {
            Ok(match shape {
                OverlayShape::Circle { center, radius_px } => OverlayShape::Circle {
                    center: point(center)?,
                    radius_px,
                },
                OverlayShape::Box { bounds } => OverlayShape::Box { bounds },
                OverlayShape::Arrow { from, to } => OverlayShape::Arrow {
                    from: point(from)?,
                    to: point(to)?,
                },
                OverlayShape::Label { at, text } => OverlayShape::Label {
                    at: point(at)?,
                    text,
                },
            })
        })
        .collect::<Result<Vec<_>, DesktopError>>()
        .map_err(ControlError::from)
}

/// Presented shapes with the reference rectangle they were drawn against,
/// so HUD repaints after a later capture keep them on the same monitor.
pub(super) struct Annotations {
    pub bounds: Rect,
    pub shapes: Vec<OverlayShape>,
}

pub(super) fn append(
    scene: &mut crate::overlay::Scene,
    changes: Vec<OverlayShape>,
    frame: &Observation,
    base: Rect,
) -> Result<(), ControlError> {
    if scene.shapes.is_empty() {
        scene.bounds = base;
        scene.shapes = rebase(changes, frame.bounds, base)?;
    } else if scene.bounds == base {
        scene.shapes.extend(rebase(changes, frame.bounds, base)?);
    } else {
        // A scene has one reference rectangle. Preserve each batch's pixel
        // centers when combining annotations from different captures by
        // mapping both through desktop pixels (falling back to the new
        // frame's source bounds when no monitor layout is known).
        let desktop = crate::desktop::CoordinateMapper::new(frame.monitors.clone())
            .and_then(|mapper| mapper.bounds(None))
            .unwrap_or(base);
        scene.shapes = rebase(std::mem::take(&mut scene.shapes), scene.bounds, desktop)?;
        scene.shapes.extend(rebase(changes, frame.bounds, desktop)?);
        scene.bounds = desktop;
    }
    Ok(())
}
