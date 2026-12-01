//! math-cat composition (Part 6 X-2): the law harnesses registered
//! against a composition-local instance, exactly the consumption
//! pattern ADR-0026 intends - a consumer defines its own type, enables
//! the `laws` feature, and inherits the harnesses.

#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use math_cat::laws;
use math_cat::{compose_inj, id_inj, pair_inj, Group, Monoid, Semigroup};

/// A composition-local group: wrapping u64 addition. The law harness
/// REJECTED the first draft of this instance (saturating addition
/// breaks the inverse law: MAX.inverse() = 1, but MAX + 1 saturates
/// and the identity never comes back) - which is the kit working as
/// designed. Wrapping addition is a true group on u64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrappingAdd(pub u64);

impl Semigroup for WrappingAdd {
    fn samples() -> Vec<Self> {
        vec![
            Self(0),
            Self(1),
            Self(42),
            Self(u64::MAX),
            Self(u64::MAX - 1),
        ]
    }
    fn combine(self, other: Self) -> Self {
        Self(self.0.wrapping_add(other.0))
    }
}

impl Monoid for WrappingAdd {
    fn id() -> Self {
        Self(0)
    }
}

impl Group for WrappingAdd {
    fn inverse(self) -> Self {
        Self(self.0.wrapping_neg())
    }
}

/// The composition-local group passes the estate's law harnesses.
#[test]
fn law_group_wrapping_add() {
    laws::group::<WrappingAdd>();
}

/// The injective witnesses compose on composition-local types: the
/// construction-tier seal means any `Injective` value in this crate is
/// a composition of known-injective combinators.
#[test]
fn injective_witness_chain_on_local_types() {
    // pair over u64, pair over the pair object, compose: the witness
    // chain types line up as u64 -> (u64,u64) -> ((u64,u64),(u64,u64))
    let f1 = pair_inj(id_inj());
    let g = pair_inj(id_inj::<(u64, u64)>());
    let composed = compose_inj(g, f1);
    let ((a, b), (c, d)) = composed.apply(11u64);
    assert_eq!((a, b, c, d), (11, 11, 11, 11), "witness chain round-trips");
    assert_eq!(composed.depth(), 3);
}

/// num-linalg: solve on a composition-local system, residual bound
/// pinned, inverse reconstructs the identity - the crate's accuracy
/// claim, exercised on released artifacts.
#[test]
fn num_linalg_solve_accuracy() {
    // 3x3 non-singular system (hand-checked: x = [1, 1, 1])
    let a = [4.0, 1.0, 2.0, 1.0, 5.0, 3.0, 2.0, 3.0, 6.0];
    let b = [7.0, 9.0, 11.0];
    let x = num_linalg::solve(&a, &b, 3).expect("non-singular");
    let r = num_linalg::residual_inf(&a, &x, &b, 3).expect("shapes ok");
    assert!(r <= 1e-9, "residual {r} > 1e-9");

    let inv = num_linalg::inverse(&a, 3).expect("non-singular");
    let identity = num_linalg::matmul(&a, &inv, 3).expect("shapes ok");
    for (idx, want) in [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        .into_iter()
        .enumerate()
    {
        assert!(
            (identity[idx] - want).abs() <= 1e-9,
            "A·A⁻¹[{idx}] = {}",
            identity[idx]
        );
    }

    // cholesky on a constructed-SPD 2x2
    let spd = [4.0, 2.0, 2.0, 3.0]; // positive definite
    let l = num_linalg::cholesky(&spd, 2).expect("SPD");
    // L = [[2, 0], [1, sqrt(2)]]
    assert_eq!(l[0], 2.0);
    assert!((l[3] - (2.0f64).sqrt()).abs() <= 1e-12);
    // singular system refused
    assert_eq!(
        num_linalg::solve(&[1.0, 2.0, 2.0, 4.0], &[1.0, 2.0], 2),
        None
    );
}
