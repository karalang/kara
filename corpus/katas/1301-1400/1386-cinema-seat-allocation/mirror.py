#!/usr/bin/env python3
"""Mirror for kata 1386: replicates the LCG harnesses, writes expected.out."""
import pathlib
base = pathlib.Path(__file__).parent

def nxt(seed):
    seed = (seed * 1103515245 + 12345) % 2147483648
    return seed, seed // 65536

def drawn(count, rows, seed):
    out = []
    for _ in range(count):
        seed, r = nxt(seed); row = r % rows + 1
        seed, r = nxt(seed); seat = r % 10 + 1
        out.append((row, seat))
    return out, seed

def row_families(mask):
    left = mask & 0b0111100000 == 0
    mid = mask & 0b0001111000 == 0
    right = mask & 0b0000011110 == 0
    return 2 if left and right else 1 if left or mid or right else 0

def count(n, reserved):
    rows = {}
    for row, seat in reserved:
        rows[row] = rows.get(row, 0) | (1 << (10 - seat))
    return (n - len(rows)) * 2 + sum(row_families(m) for m in rows.values())

def harness(bign):
    ex = [count(3, [(1,2),(1,3),(1,8),(2,6),(3,1),(3,10)]), count(2, []),
          count(2, [(2,1),(1,8),(2,6)]), count(1, [(1,5)])]
    lines = [" ".join(map(str, ex))]
    seed = 42
    big, seed = drawn(bign, bign // 2, seed)
    lines.append(f"{bign} reserved: {count(bign // 2, big)}")
    seed = 1386; check = 0; total = 0
    for _ in range(2000):
        seed, r = nxt(seed); n = r % 8 + 1
        seed, r = nxt(seed); c = r % 20
        reserved, seed = drawn(c, n, seed)
        got = count(n, reserved)
        total += got; check = (check * 131 + got) % 1000000007
    lines.append(f"2000 random cases: total {total}, checksum {check}")
    return "\n".join(lines) + "\n"

for arm, bign in [("max_number_of_families", 100000), ("max_number_of_families_solution", 100000), ("max_number_of_families_brute", 2000)]:
    (base / arm / "expected.out").write_text(harness(bign))

seed = 1386; pool = []
for _ in range(400000):
    seed, r = nxt(seed); row = r % 100000 + 1
    seed, r = nxt(seed); seat = r % 10 + 1
    pool.append((row, seat))
check = 0
for w in range(50):
    off = (w * 7919) % 200000
    check = (check * 131 + count(100000, pool[off:off+200000])) % 1000000007
for arm in ["max_number_of_families", "max_number_of_families_solution"]:
    (base / "bench" / arm / "expected.out").write_text(f"1386 bench checksum {check}\n")

seed = 1386; check = 0
for _ in range(2000):
    seed, r = nxt(seed); n = r % 8 + 1
    seed, r = nxt(seed); c = r % 20
    reserved, seed = drawn(c, n, seed)
    check = (check * 131 + count(n, reserved)) % 1000000007
(base / "differential" / "expected.out").write_text(f"2000 cases: checksum {check}, 16000 checks over 3 arms: 0 failures\n")
print("mirror done")
