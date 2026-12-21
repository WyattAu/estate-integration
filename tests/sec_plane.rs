//! STAGED: the security posture plane (sec-graph, sec-inventory) is
//! unpublished, so this file is not a cargo test target.
//!
//! TODO(publish): when sec-kit's crates are on crates.io, move this file to
//! `tests/sec_plane.rs`, add exact pins to Cargo.toml, and drop this header.
//! The publish plan is in `tests/staged/README.md`.
//!
//! Composed flow: entry-point inventory -> unauthenticated matrix ->
//! exposure graph -> blast radius -> attack path over the bridged node ids.

#![allow(clippy::expect_used, clippy::panic)]

use sec_graph::{EdgeKind, NodeKind, TrustGraph, TypedEdge};
use sec_inventory::{
    exposure_graph, AuthKind, EntryPoint, Inventory, Method, SourceKind, UnauthenticatedMatrix,
};

fn entry(name: &str, route: &str, methods: &[Method], auth: AuthKind) -> EntryPoint {
    EntryPoint::new(name, route, methods, auth, SourceKind::Static)
}

#[test]
fn inventory_matrix_exposure_and_blast_radius() {
    let mut inventory = Inventory::new();
    inventory.add(entry(
        "admin-console",
        "/api/admin",
        &[Method::Get],
        AuthKind::None,
    ));
    inventory.add(entry(
        "orders-list",
        "/api/orders",
        &[Method::Get],
        AuthKind::Required,
    ));
    inventory.add(entry(
        "orders-create",
        "/api/orders",
        &[Method::Post],
        AuthKind::Required,
    ));
    inventory.add(entry("health", "/health", &[], AuthKind::None));
    assert_eq!(inventory.len(), 3, "one entry per normalized route");
    assert_eq!(inventory.method_count(), 4);

    let orders = inventory
        .entries()
        .iter()
        .find(|candidate| candidate.route() == "/api/orders")
        .expect("orders entry");
    assert_eq!(orders.methods(), &[Method::Get, Method::Post][..]);
    assert_eq!(orders.auth(), AuthKind::Required);

    let matrix = UnauthenticatedMatrix::cross(&inventory, |candidate| {
        candidate.route().starts_with("/api")
    });
    assert_eq!(matrix.internet_facing(), 2);
    assert_eq!(matrix.methods_examined(), 4);
    assert_eq!(matrix.findings(), 1, "only the unauthenticated admin GET");
    assert_eq!(matrix.flagged_entries(), 1);
    assert_eq!(matrix.finding_fraction(), Some(0.25));

    let exposure = exposure_graph(&inventory).expect("non-empty inventory");
    assert_eq!(exposure.graph().node_count(), 5);
    let api = exposure.service_node("api").expect("api surface");
    let health = exposure.service_node("health").expect("health surface");
    let admin = exposure.entry_node("/api/admin").expect("admin entry");
    let orders_node = exposure.entry_node("/api/orders").expect("orders entry");
    let health_entry = exposure.entry_node("/health").expect("health entry");

    let radius = exposure.blast_radius(api);
    assert!(radius.contains(admin));
    assert!(radius.contains(orders_node));
    assert!(!radius.contains(health_entry));
    assert_eq!(exposure.blast_radius(health).count(), 2);

    // Compose the bridged node ids with a dependency tail: the admin entry
    // reaches the api surface, which holds a credential, which unlocks the
    // asset. The exposure graph supplies the first hop and the ids.
    let base = exposure.graph();
    let mut nodes: Vec<NodeKind> = (0..base.node_count())
        .map(|vertex| base.node_kind(vertex).expect("kind per node"))
        .collect();
    let credential = nodes.len();
    let asset = credential + 1;
    nodes.push(NodeKind::Credential);
    nodes.push(NodeKind::Asset);
    let mut edges = base.edges();
    edges.push(TypedEdge::new(api, credential, EdgeKind::Trust, 2));
    edges.push(TypedEdge::new(credential, asset, EdgeKind::Escalation, 3));
    let composed = TrustGraph::new(&nodes, &edges).expect("composed graph");

    let path = composed
        .min_attack_path(&[admin], &[asset])
        .expect("path from the unauthenticated admin entry to the asset");
    assert_eq!(path.cost(), 6, "1 exposure + 2 trust + 3 escalation");
    assert_eq!(path.hops(), 3);
    assert_eq!(path.vertices(), &[admin, api, credential, asset]);
}
