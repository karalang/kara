#!/usr/bin/env python3
"""Mirror for kata 1389: replicates the LCG harnesses, writes expected.out."""
import pathlib
base = pathlib.Path(__file__).parent

def nxt(seed):
    seed = (seed * 1103515245 + 12345) % 2147483648
    return seed, seed // 65536

def drawn(n, seed):
    nums, index = [], []
    for i in range(n):
        seed, r = nxt(seed); nums.append(r % 1000)
        seed, r = nxt(seed); index.append(r % (i + 1))
    return nums, index, seed

def build(nums, index):
    out = []
    for v, at in zip(nums, index):
        out.insert(at, v)
    return out

def checksum(v):
    check = 0
    for x in v:
        check = (check * 131 + x) % 1000000007
    return check

def harness(bign):
    ex = [build([0,1,2,3,4],[0,1,2,2,1]), build([1,2,3,4,0],[0,1,2,3,0]), build([1],[0])]
    lines = [" | ".join(",".join(map(str, e)) for e in ex)]
    seed = 42
    nums, index, seed = drawn(bign, seed)
    lines.append(f"{bign} numbers: {checksum(build(nums, index))}")
    seed = 1389; check = 0
    for _ in range(2000):
        seed, r = nxt(seed); n = r % 30 + 1
        nums, index, seed = drawn(n, seed)
        check = (check * 131 + checksum(build(nums, index))) % 1000000007
    lines.append(f"2000 random cases: checksum {check}")
    return "\n".join(lines) + "\n"

for arm, bign in [("create_target_array", 100000), ("create_target_array_solution", 10000), ("create_target_array_brute", 2000)]:
    (base / arm / "expected.out").write_text(harness(bign))

seed = 1389; check = 0
for _ in range(100):
    nums, index, seed = drawn(10000, seed)
    for x in build(nums, index):
        check = (check * 131 + x) % 1000000007
for arm in ["create_target_array", "create_target_array_solution"]:
    (base / "bench" / arm / "expected.out").write_text(f"1389 bench checksum {check}\n")

seed = 1389; check = 0
for _ in range(2000):
    seed, r = nxt(seed); n = r % 30 + 1
    nums, index, seed = drawn(n, seed)
    check = (check * 131 + checksum(build(nums, index))) % 1000000007
(base / "differential" / "expected.out").write_text(f"2000 cases: checksum {check}, 16000 checks over 3 arms: 0 failures\n")
print("mirror done")
