// SPDX-License-Identifier: Apache-2.0 OR MIT
// SPDX-FileCopyrightText: Copyright the GeoVortex contributors

//! The read path against a real file.
//!
//! `VOPC_TEST_FILE` names one; without it these skip, as the benchmark's own tests do when
//! their corpus is absent.

use vopc::Bounds;
use vopc::Delivery;
use vopc::Query;
use vopc::VopcFile;

fn test_file() -> Option<std::path::PathBuf> {
    std::env::var("VOPC_TEST_FILE").ok().map(std::path::PathBuf::from).filter(|p| p.exists())
}

/// A file without a declaration is refused by `open` and read by `open_undeclared`.
///
/// The refusal is the point: a reader may not present a non-conforming file as conforming, so
/// the opt-out has to be spelled at the call site.
#[tokio::test]
async fn an_undeclared_file_is_refused_by_open_and_read_by_the_opt_out() {
    let Some(path) = test_file() else {
        eprintln!("skipping: set VOPC_TEST_FILE");
        return;
    };
    let session = vopc::session();

    match VopcFile::open(&path, &session).await {
        Err(vopc::Error::NoDeclaration) => {}
        Err(other) => panic!("expected NoDeclaration, got {other}"),
        Ok(_) => panic!("a file with no io.geovortex.index declaration was accepted"),
    }

    let file = VopcFile::open_undeclared(&path, &session)
        .await
        .expect("the opt-out should read a pre-declaration file");
    assert!(file.info().points > 0, "no points reported");
    assert!(
        file.info().columns.iter().any(|c| c == "position"),
        "no position column: {:?}",
        file.info().columns
    );
}

/// A level-bounded query yields batches, and coordinates decode through one accessor whatever
/// the file stores.
#[tokio::test]
async fn a_bounded_query_yields_batches_whose_coordinates_decode() {
    use futures::StreamExt as _;

    let Some(path) = test_file() else {
        eprintln!("skipping: set VOPC_TEST_FILE");
        return;
    };
    let session = vopc::session();
    let file = VopcFile::open_undeclared(&path, &session).await.unwrap();

    let query = Query::new().level_at_most(3);
    assert_eq!(query.requested_delivery(), Delivery::Ordered, "ordered is the default");
    assert_eq!(
        file.delivery_in_force(&query),
        Delivery::Ordered,
        "the order in force must be reportable, not assumed"
    );
    // Asking for unordered is served ordered, which is conformant, and the file says so rather
    // than the query answering for it.
    let unordered = Query::new().delivered(Delivery::Unordered);
    assert_eq!(unordered.requested_delivery(), Delivery::Unordered);
    assert_eq!(file.delivery_in_force(&unordered), Delivery::Ordered);

    let mut stream = file.batches(&query).unwrap();
    let mut batches = 0u64;
    let mut rows = 0u64;
    let mut buf: Vec<f64> = Vec::new();
    let mut finite = 0u64;

    while let Some(batch) = stream.next().await {
        let batch = batch.unwrap();
        batches += 1;
        rows += batch.len() as u64;

        let coords = batch.coords().unwrap().expect("position was projected");
        assert_eq!(coords.x.len(), batch.len(), "an axis is the wrong length");

        buf.resize(batch.len(), 0.0);
        coords.x.decode_into(&mut buf);
        finite += buf.iter().filter(|v| v.is_finite()).count() as u64;

        // Whichever the representation, exactly one of the two probes answers.
        assert!(
            coords.x.as_f64().is_some() ^ coords.x.stored().is_some(),
            "a representation probe answered both ways or neither"
        );
        if batches >= 4 {
            break;
        }
    }
    assert!(batches > 0, "a level-bounded query yielded no batches");
    assert_eq!(finite, rows, "a decoded coordinate was not finite");
}

/// Bounds stating a reference system the file does not have are refused, naming both.
#[tokio::test]
async fn bounds_in_a_foreign_crs_are_refused() {
    let Some(path) = test_file() else {
        eprintln!("skipping: set VOPC_TEST_FILE");
        return;
    };
    let session = vopc::session();
    let file = VopcFile::open_undeclared(&path, &session).await.unwrap();

    let foreign = Query::new().within(Bounds::in_crs(
        "EPSG:4326",
        [-180.0, -90.0, -1e4],
        [180.0, 90.0, 1e4],
    ));
    match file.batches(&foreign) {
        Err(vopc::Error::CrsMismatch { .. }) => {}
        Err(other) => panic!("expected CrsMismatch, got {other}"),
        Ok(_) => panic!("bounds in a foreign reference system were accepted"),
    }

    // The same box, with the caller asserting the frame, is served.
    let asserted = Query::new()
        .within(Bounds::in_file_crs([-1e9, -1e9, -1e9], [1e9, 1e9, 1e9]));
    let _ = file.batches(&asserted).expect("in_file_crs should be served");
}
