use std::collections::HashSet;

use pockettsql_parser::{BinaryOp, Expr};

/// A column member of an equivalence class identified by relation index,
/// SQL alias (for display/expression emission), and column name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EquivMember {
    pub rel_idx: usize,
    pub rel_alias: String,
    pub col_name: String,
}

#[derive(Debug, Clone, Default)]
pub struct EquivalenceClass {
    pub members: Vec<EquivMember>,
    pub constants: Vec<Expr>,
}

/// PostgreSQL `equivclass.c`-inspired equivalence class manager.
///
/// Collects equality predicates from `WHERE` and `INNER JOIN ... ON` clauses,
/// computes the transitive closure via Union-Find merging, and synthesizes:
/// 1. Derived constant filters (`A.k = B.k AND B.k = 42` => `A.k = 42`)
/// 2. Transitive join edges (`A.k = B.k AND B.k = C.k` => `(A.k, C.k)`)
#[derive(Debug, Clone, Default)]
pub struct EquivalenceSet {
    pub classes: Vec<EquivalenceClass>,
}

impl EquivalenceSet {
    pub fn new() -> Self {
        Self {
            classes: Vec::new(),
        }
    }

    fn find_member_class(&self, rel_idx: usize, col_lower: &str) -> Option<usize> {
        self.classes.iter().position(|ec| {
            ec.members
                .iter()
                .any(|m| m.rel_idx == rel_idx && m.col_name.eq_ignore_ascii_case(col_lower))
        })
    }

    fn merge_classes(&mut self, idx_a: usize, idx_b: usize) -> usize {
        if idx_a == idx_b {
            return idx_a;
        }
        let (keep, drop) = if idx_a < idx_b {
            (idx_a, idx_b)
        } else {
            (idx_b, idx_a)
        };
        let removed = self.classes.remove(drop);
        for m in removed.members {
            if !self.classes[keep]
                .members
                .iter()
                .any(|x| x.rel_idx == m.rel_idx && x.col_name.eq_ignore_ascii_case(&m.col_name))
            {
                self.classes[keep].members.push(m);
            }
        }
        for c in removed.constants {
            if !self.classes[keep].constants.contains(&c) {
                self.classes[keep].constants.push(c);
            }
        }
        keep
    }

    pub fn add_equality(&mut self, lhs: EquivMember, rhs: EquivMember) {
        if lhs.rel_idx == rhs.rel_idx && lhs.col_name.eq_ignore_ascii_case(&rhs.col_name) {
            return;
        }
        let c1 = self.find_member_class(lhs.rel_idx, &lhs.col_name);
        let c2 = self.find_member_class(rhs.rel_idx, &rhs.col_name);
        match (c1, c2) {
            (Some(i1), Some(i2)) => {
                self.merge_classes(i1, i2);
            }
            (Some(i1), None) => {
                self.classes[i1].members.push(rhs);
            }
            (None, Some(i2)) => {
                self.classes[i2].members.push(lhs);
            }
            (None, None) => {
                self.classes.push(EquivalenceClass {
                    members: vec![lhs, rhs],
                    constants: Vec::new(),
                });
            }
        }
    }

    pub fn add_const_equality(&mut self, member: EquivMember, const_expr: Expr) {
        let idx = match self.find_member_class(member.rel_idx, &member.col_name) {
            Some(i) => i,
            None => {
                self.classes.push(EquivalenceClass {
                    members: vec![member],
                    constants: Vec::new(),
                });
                self.classes.len() - 1
            }
        };
        if !self.classes[idx].constants.contains(&const_expr) {
            self.classes[idx].constants.push(const_expr);
        }
    }

    /// Returns implied `col = const` filters for every relation in any class with constants.
    pub fn implied_const_filters(&self) -> Vec<(usize, Expr)> {
        let mut out = Vec::new();
        for ec in &self.classes {
            for c in &ec.constants {
                for m in &ec.members {
                    let col_expr = Expr::CompoundIdent(vec![m.rel_alias.clone(), m.col_name.clone()]);
                    let pred = Expr::BinaryOp {
                        op: BinaryOp::Eq,
                        left: Box::new(col_expr),
                        right: Box::new(c.clone()),
                    };
                    out.push((m.rel_idx, pred));
                }
            }
        }
        out
    }

    /// Returns all cross-relation join pairs `(lhs, rhs)` implied by equivalence classes.
    pub fn implied_join_pairs(&self) -> Vec<(EquivMember, EquivMember)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for ec in &self.classes {
            for i in 0..ec.members.len() {
                for j in (i + 1)..ec.members.len() {
                    let a = &ec.members[i];
                    let b = &ec.members[j];
                    if a.rel_idx != b.rel_idx {
                        let key = if a.rel_idx < b.rel_idx {
                            (
                                a.rel_idx,
                                a.col_name.to_ascii_lowercase(),
                                b.rel_idx,
                                b.col_name.to_ascii_lowercase(),
                            )
                        } else {
                            (
                                b.rel_idx,
                                b.col_name.to_ascii_lowercase(),
                                a.rel_idx,
                                a.col_name.to_ascii_lowercase(),
                            )
                        };
                        if seen.insert(key) {
                            out.push((a.clone(), b.clone()));
                        }
                    }
                }
            }
        }
        out
    }
}
