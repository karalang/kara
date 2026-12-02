//! Kata 2545's iterator arm wrote `score.into_iter().map(|row| (row[k],
//! row))`: a tuple whose first part reads a place rooted in `row` and
//! whose second part moves `row`. MIR lowering took every operand for
//! plain (a bare name runs no code), so it read `row[k]` when it built
//! the tuple, after the move, and `check` refused the program with E0516
//! and a fix that cloned the whole row. A bare name whose type is not
//! `Copy` now counts as an effect, so the places before it are read
//! first, left to right as written (B-2026-12-02-232).

use std::path::PathBuf;
use std::process::Command;

fn program(name: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("karac-k2545-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("main.kara");
    std::fs::write(&f, src).unwrap();
    f
}

fn karac(args: &[&str], f: &PathBuf) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_karac"))
        .args(args)
        .arg(f)
        .output()
        .expect("karac");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn checks_and_runs(name: &str, src: &str, expected: &str) {
    let f = program(name, src);
    let (ok, out) = karac(&["check"], &f);
    assert!(ok, "check: {out}");
    let (ok, out) = karac(&["__mir-run"], &f);
    assert!(ok, "__mir-run: {out}");
    assert_eq!(out, expected);
}

#[test]
fn an_index_into_a_vec_is_read_before_the_tuple_moves_it() {
    checks_and_runs(
        "index",
        "fn take(v: own Vec[i64]) -> (i64, Vec[i64]) {
    (v[0], v)
}

fn main() {
    let (first, v) = take([7, 8, 9].to_vec());
    println(f\"{first} {v}\");
}
",
        "7 [7, 8, 9]\n",
    );
}

#[test]
fn a_map_closure_keys_each_row_by_one_of_its_cells() {
    checks_and_runs(
        "rows",
        "fn by_column(rows: own Vec[Vec[i64]], k: i64) -> Vec[Vec[i64]] {
    let keyed: SortedMap[i64, Vec[i64]] = rows.into_iter().map(|row| (row[k], row)).collect();
    keyed.into_iter().map(|(_, row)| row).collect()
}

fn main() {
    println(f\"{by_column([[1, 30].to_vec(), [2, 10].to_vec(), [3, 20].to_vec()].to_vec(), 1)}\");
}
",
        "[[2, 10], [3, 20], [1, 30]]\n",
    );
}

/// A guard, not a pin: a field read before the struct moves already
/// passed, and the fix must keep it so.
#[test]
fn a_field_of_a_struct_is_read_before_the_struct_moves() {
    checks_and_runs(
        "field",
        "struct Named {
    name: String,
    rank: i64,
}

fn split(n: own Named) -> (i64, Named) {
    (n.rank, n)
}

fn main() {
    let (rank, n) = split(Named { name: \"ada\".to_string(), rank: 3 });
    println(f\"{rank} {n.name}\");
}
",
        "3 ada\n",
    );
}
