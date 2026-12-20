#!/usr/bin/env python3
"""Mirror for kata 1385: replicates the LCG harnesses, writes expected.out."""
import pathlib
base = pathlib.Path(__file__).parent

def nxt(seed):
    seed = (seed * 1103515245 + 12345) % 2147483648
    return seed, seed // 65536

def drawn(n, span, seed):
    out = []
    for _ in range(n):
        seed, r = nxt(seed)
        out.append(r % span - span // 2)
    return out, seed

def count(a1, a2, d):
    return sum(1 for x in a1 if all(abs(x - y) > d for y in a2))

def harness(bign):
    lines = [f"{count([4,5,8],[10,9,1,8],2)} {count([1,4,2,3],[-4,-3,6,10,20,30],3)} {count([2,1,100,3],[-5,-2,10,-3,7],6)} {count([1],[1],0)}"]
    seed = 42
    big1, seed = drawn(bign, 30001, seed)
    big2, seed = drawn(bign, 30001, seed)
    import bisect
    s2 = sorted(big2)
    big = sum(1 for x in big1 if (i := bisect.bisect_left(s2, x - 0)) == len(s2) or s2[i] > x + 0)
    lines.append(f"{bign} numbers: {big}")
    seed = 1385; check = 0; total = 0
    for _ in range(2000):
        seed, r = nxt(seed); n = r % 30 + 1
        arr1, seed = drawn(n, 21, seed)
        seed, r = nxt(seed); m = r % 30 + 1
        arr2, seed = drawn(m, 21, seed)
        seed, r = nxt(seed); d = r % 6
        got = count(arr1, arr2, d)
        total += got; check = (check * 131 + got) % 1000000007
    lines.append(f"2000 random cases: total {total}, checksum {check}")
    return "\n".join(lines) + "\n"

for arm, bign in [("find_the_distance_value", 100000), ("find_the_distance_value_solution", 100000), ("find_the_distance_value_brute", 3000)]:
    (base / arm / "expected.out").write_text(harness(bign))

# bench
seed = 1385; pool = []
for _ in range(400000):
    seed, r = nxt(seed); pool.append(r % 30001 - 15000)
import bisect
check = 0
for w in range(500):
    off = (w * 7919) % 180000
    a1 = pool[off:off+20000]; a2 = sorted(pool[200000+off:220000+off])
    got = sum(1 for x in a1 if (i := bisect.bisect_left(a2, x - 1)) == len(a2) or a2[i] > x + 1)
    check = (check * 131 + got) % 1000000007
for arm in ["find_the_distance_value", "find_the_distance_value_solution"]:
    (base / "bench" / arm / "expected.out").write_text(f"1385 bench checksum {check}\n")

# differential
seed = 1385; check = 0
for _ in range(2000):
    seed, r = nxt(seed); n = r % 14 + 1
    arr1, seed = drawn(n, 21, seed)
    seed, r = nxt(seed); m = r % 14 + 1
    arr2, seed = drawn(m, 21, seed)
    seed, r = nxt(seed); d = r % 6
    check = (check * 131 + count(arr1, arr2, d)) % 1000000007
(base / "differential" / "expected.out").write_text(f"2000 cases: checksum {check}, 16000 checks over 3 arms: 0 failures\n")
print("mirror done")
