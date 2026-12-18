//! The brute-force [`ScanTopK`] baseline implementation of [`OrderIndex`].
//!
//! Kept as the reference/redundant path: it re-ranks all results per query, so
//! it is correct but O(N) per `top_k`/`best`. Used to (a) give an independent
//! implementation for differential testing against the envelope, and (b) serve
//! as the fallback when the `envelope` Cargo feature is off.

use alloy_primitives::{I256, U256};
use std::fmt::Debug;

use crate::order_index::{
    net_of, validate_gas_price, validate_point, IdKey, OrderIndex, OrderIndexError,
};

/// A straightforward, correct order index: store results and re-rank on query.
#[derive(Clone, Debug, Default)]
pub struct ScanTopK<Id> {
    points: Vec<(Id, U256, U256)>, // (id, gas, gross)
}

impl<Id> ScanTopK<Id> {
    #[must_use]
    pub fn new() -> Self {
        Self { points: Vec::new() }
    }
}

impl<Id: IdKey> OrderIndex<Id> for ScanTopK<Id> {
    fn insert(&mut self, id: Id, gas: U256, gross: U256) -> Result<(), OrderIndexError> {
        let (gas, gross) = validate_point(gas, gross)?;
        if let Some(p) = self.points.iter_mut().find(|(i, ..)| *i == id) {
            p.1 = gas;
            p.2 = gross;
        } else {
            self.points.push((id, gas, gross));
        }
        Ok(())
    }

    fn remove(&mut self, id: &Id) -> bool {
        if let Some(pos) = self.points.iter().position(|(i, ..)| i == id) {
            self.points.swap_remove(pos);
            true
        } else {
            false
        }
    }

    fn update(&mut self, id: Id, gas: U256, gross: U256) -> Result<bool, OrderIndexError> {
        let (gas, gross) = validate_point(gas, gross)?;
        if let Some(p) = self.points.iter_mut().find(|(i, ..)| *i == id) {
            p.1 = gas;
            p.2 = gross;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn best(&self, x: U256) -> Result<Option<Id>, OrderIndexError> {
        validate_gas_price(x)?;
        // `rank` orders (net desc, id asc); the first element is the best, so
        // take the minimum under `rank`.
        Ok(self
            .points
            .iter()
            .map(|(id, gas, gross)| (net_of(*gross, *gas, x), *id))
            .min_by(|a, b| rank(a, b))
            .map(|(_, id)| id))
    }

    fn top_k(&self, x: U256, k: usize) -> Result<Vec<Id>, OrderIndexError> {
        validate_gas_price(x)?;
        if k == 0 {
            return Ok(Vec::new());
        }
        let mut ranked: Vec<(I256, Id)> = self
            .points
            .iter()
            .map(|(id, gas, gross)| (net_of(*gross, *gas, x), *id))
            .collect();
        ranked.sort_by(|a, b| rank(a, b));
        ranked.truncate(k);
        Ok(ranked.into_iter().map(|(_, id)| id).collect())
    }

    fn top_k_floor(&self, x: U256, k: usize, min_net: I256) -> Result<Vec<Id>, OrderIndexError> {
        validate_gas_price(x)?;
        let mut ranked: Vec<(I256, Id)> = self
            .points
            .iter()
            .map(|(id, gas, gross)| (net_of(*gross, *gas, x), *id))
            .filter(|(n, _)| *n >= min_net)
            .collect();
        ranked.sort_by(|a, b| rank(a, b));
        ranked.truncate(k);
        Ok(ranked.into_iter().map(|(_, id)| id).collect())
    }

    fn len(&self) -> usize {
        self.points.len()
    }

    fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// Order two `(net, id)` rows: net descending, then id ascending (total order).
fn rank<Id: Ord>(a: &(I256, Id), b: &(I256, Id)) -> core::cmp::Ordering {
    b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1))
}
