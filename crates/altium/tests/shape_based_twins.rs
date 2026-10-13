//! `ShapeBasedRegions6` / `ShapeBasedComponentBodies6`: the arc-exact twins
//! Altium keeps beside every region and component body. The reader hangs
//! each twin's outline on its primitive (`shape_outline`), the writer
//! rebuilds both streams from the primitives, and a primitive moved without
//! its shape is refused instead of written with a stale twin.

#![allow(clippy::field_reassign_with_default)]

use altium::coord::{Coord, CoordPoint};
use altium::pcb::{self, ShapeVertex};

fn pt(x_mil: f64, y_mil: f64) -> CoordPoint {
    CoordPoint::new(Coord::from_mils(x_mil), Coord::from_mils(y_mil))
}

/// A 100 x 60 mil pad-like region whose right side is a half circle: the
/// regions6 outline is the arc in straight pieces, the shape keeps it exact.
fn rounded_region() -> pcb::Region {
    let mut region = pcb::Region::default();
    region.layer = 1;
    let mut outline = vec![pt(0.0, 0.0), pt(70.0, 0.0)];
    for k in 1..12 {
        let a = (-90.0 + 15.0 * f64::from(k)).to_radians();
        outline.push(pt(70.0 + 30.0 * a.cos(), 30.0 + 30.0 * a.sin()));
    }
    outline.extend([pt(70.0, 60.0), pt(0.0, 60.0)]);
    region.outline_exact = outline
        .iter()
        .map(|p| (f64::from(p.x.to_raw()), f64::from(p.y.to_raw())))
        .collect();
    region.outline = outline;
    let v = |p: CoordPoint| ShapeVertex {
        point: p,
        ..ShapeVertex::default()
    };
    region.shape_outline = Some(vec![
        v(pt(0.0, 0.0)),
        ShapeVertex {
            is_round: true,
            point: pt(70.0, 0.0),
            center: pt(70.0, 30.0),
            radius: Coord::from_mils(30.0),
            start_angle: 270.0,
            end_angle: 90.0,
        },
        v(pt(70.0, 60.0)),
        v(pt(0.0, 60.0)),
        v(pt(0.0, 0.0)),
    ]);
    region
}

fn body() -> pcb::ComponentBody {
    let mut body = pcb::ComponentBody::default();
    body.outline = vec![
        pt(-20.0, -10.0),
        pt(20.0, -10.0),
        pt(20.0, 10.0),
        pt(-20.0, 10.0),
    ];
    body
}

fn board() -> pcb::Document {
    let mut doc = pcb::Document::default();
    doc.regions.push(rounded_region());
    doc.component_bodies.push(body());
    doc
}

fn reread(doc: &pcb::Document) -> pcb::Document {
    pcb::Document::from_bytes(doc.to_bytes().expect("writes")).expect("reads")
}

#[test]
fn twins_are_modelled_and_round_trip() {
    let back = reread(&board());
    assert!(
        back.additional_streams
            .keys()
            .all(|k| !k.starts_with("ShapeBased"))
    );
    assert_eq!(
        back.regions[0].shape_outline,
        board().regions[0].shape_outline
    );
    // The body had none: a straight twin derived from its outline, closed.
    let shape = back.component_bodies[0]
        .shape_outline
        .as_ref()
        .expect("derived");
    assert_eq!(shape.len(), 5);
    assert_eq!(
        shape.first().map(|v| v.point),
        shape.last().map(|v| v.point)
    );
    assert!(back.diagnostics.is_empty(), "{:?}", back.diagnostics);
    // The accessor still reports the regions' twins.
    let twins = back.shape_based_regions().expect("twins");
    assert_eq!(twins.len(), 1);
    assert_eq!(twins[0].vertices.iter().filter(|v| v.is_round).count(), 1);
    // Writing again is stable.
    assert_eq!(reread(&back).regions, back.regions);
}

#[test]
fn a_region_moved_without_its_shape_is_refused() {
    let mut doc = board();
    for p in &mut doc.regions[0].outline {
        p.x += Coord::from_mils(100.0);
    }
    let err = doc.to_bytes().expect_err("a stale twin is refused");
    assert!(err.to_string().contains("shape_outline"), "{err}");

    // Moving the shape with it is fine...
    let mut doc = board();
    let d = Coord::from_mils(100.0);
    for p in &mut doc.regions[0].outline {
        p.x += d;
    }
    for v in doc.regions[0].shape_outline.as_mut().unwrap() {
        v.point.x += d;
        if v.is_round {
            v.center.x += d;
        }
    }
    assert_eq!(
        reread(&doc).regions[0].shape_outline,
        doc.regions[0].shape_outline
    );

    // ...and so is dropping it: the twin is derived from the outline.
    let mut doc = board();
    for p in &mut doc.regions[0].outline {
        p.x += d;
    }
    doc.regions[0].shape_outline = None;
    let back = reread(&doc);
    let shape = back.regions[0].shape_outline.as_ref().expect("derived");
    assert_eq!(shape.len(), doc.regions[0].outline.len() + 1);
    assert!(shape.iter().all(|v| !v.is_round));
}

#[test]
fn a_body_moved_without_its_shape_is_refused() {
    let mut doc = board();
    doc.component_bodies[0].shape_outline = Some(
        body()
            .outline
            .iter()
            .chain(body().outline.first())
            .map(|&point| ShapeVertex {
                point,
                ..ShapeVertex::default()
            })
            .collect(),
    );
    for p in &mut doc.component_bodies[0].outline {
        p.y += Coord::from_mils(50.0);
    }
    assert!(doc.to_bytes().is_err());
}

#[test]
fn region_holes_survive_without_a_holecount() {
    let mut doc = board();
    let hole = vec![
        pt(10.0, 10.0),
        pt(20.0, 10.0),
        pt(20.0, 20.0),
        pt(10.0, 20.0),
    ];
    doc.regions[0].holes_exact = vec![
        hole.iter()
            .map(|p| (f64::from(p.x.to_raw()), f64::from(p.y.to_raw())))
            .collect(),
    ];
    doc.regions[0].holes = vec![hole];
    let back = reread(&doc);
    assert_eq!(back.regions[0].holes, doc.regions[0].holes);
    assert_eq!(
        back.shape_based_regions().unwrap()[0].holes,
        doc.regions[0].holes_exact
    );
}

#[test]
fn a_stale_twin_on_disk_is_dropped_and_rebuilt() {
    // Write a board, then reproduce what a tool that moved only Regions6 leaves
    // behind: the same file with the twin stream of the unmoved region.
    let original = board().to_bytes().expect("writes");
    let unmoved = pcb::Document::from_bytes(original).expect("reads");
    let stale_twins = {
        let mut keep = pcb::Document::default();
        keep.regions = unmoved.regions.clone();
        let bytes = keep.to_bytes().unwrap();
        let mut cf = cfb::CompoundFile::open(std::io::Cursor::new(bytes)).unwrap();
        let mut data = Vec::new();
        std::io::Read::read_to_end(
            &mut cf.open_stream("/ShapeBasedRegions6/Data").unwrap(),
            &mut data,
        )
        .unwrap();
        data
    };
    let mut moved = unmoved.clone();
    let d = Coord::from_mils(500.0);
    for p in &mut moved.regions[0].outline {
        p.x += d;
    }
    moved.regions[0]
        .outline_exact
        .iter_mut()
        .for_each(|p| p.0 += f64::from(d.to_raw()));
    moved.regions[0].shape_outline = None;
    // Hand the stale twin stream back verbatim, as an old writer would have.
    moved
        .additional_streams
        .insert("ShapeBasedRegions6/Data".into(), stale_twins);
    moved.additional_streams.insert(
        "ShapeBasedRegions6/Header".into(),
        1u32.to_le_bytes().to_vec(),
    );
    let back = pcb::Document::from_bytes(moved.to_bytes().expect("verbatim stream written"))
        .expect("reads");
    assert!(
        back.regions[0].shape_outline.is_none(),
        "the stale twin is not attached"
    );
    assert!(
        back.diagnostics
            .iter()
            .any(|d| d.message.contains("stale twin of region 0")),
        "{:?}",
        back.diagnostics
    );
    // Written again, the twin is rebuilt where the region now is.
    let healed = reread(&back);
    let shape = healed.regions[0].shape_outline.as_ref().expect("rebuilt");
    assert_eq!(shape[0].point, healed.regions[0].outline[0]);
}

/// A real board (`ALTIUM_TEST_PCBDOC`, outside the tree): every twin pairs,
/// and an unedited write gives back both shape-based streams record for record.
#[test]
fn a_real_boards_twins_round_trip() {
    let Ok(path) = std::env::var("ALTIUM_TEST_PCBDOC") else {
        println!("ALTIUM_TEST_PCBDOC names no board");
        return;
    };
    let bytes = std::fs::read(path).expect("the board reads");
    let streams = |bytes: &[u8]| {
        let mut cf = cfb::CompoundFile::open(std::io::Cursor::new(bytes.to_vec())).unwrap();
        [
            "/ShapeBasedRegions6/Data",
            "/ShapeBasedComponentBodies6/Data",
        ]
        .map(|s| {
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut cf.open_stream(s).unwrap(), &mut data).unwrap();
            data
        })
    };
    let doc = pcb::Document::from_bytes(bytes.clone()).expect("parses");
    assert!(
        doc.additional_streams
            .keys()
            .all(|k| !k.starts_with("ShapeBased")),
        "every twin pairs"
    );
    assert!(doc.regions.iter().all(|r| r.shape_outline.is_some()));
    assert!(
        doc.component_bodies
            .iter()
            .all(|b| b.shape_outline.is_some())
    );
    let written = doc.to_bytes().expect("writes");
    let (before, after) = (streams(&bytes), streams(&written));
    // Region twins share their region's raw record, so they come back byte
    // for byte; a body twin carries its body's parameters as this writer
    // formats them, so compare body twins by geometry.
    assert_eq!(before[0], after[0], "ShapeBasedRegions6 round-trips");
    let back = pcb::Document::from_bytes(written).expect("re-parses");
    assert!(
        back.diagnostics.iter().all(|d| !d.message.contains("twin")),
        "{:?}",
        back.diagnostics
    );
    assert_eq!(
        back.regions
            .iter()
            .map(|r| &r.shape_outline)
            .collect::<Vec<_>>(),
        doc.regions
            .iter()
            .map(|r| &r.shape_outline)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        back.component_bodies
            .iter()
            .map(|b| &b.shape_outline)
            .collect::<Vec<_>>(),
        doc.component_bodies
            .iter()
            .map(|b| &b.shape_outline)
            .collect::<Vec<_>>()
    );
}
