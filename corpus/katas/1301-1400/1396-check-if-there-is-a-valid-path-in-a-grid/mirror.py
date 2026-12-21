#!/usr/bin/env python3
"""Mirror for kata 1396: replicates the LCG harnesses, writes expected.out."""
import pathlib
base = pathlib.Path(__file__).parent
DIRS = {1: 12, 2: 3, 3: 6, 4: 10, 5: 5, 6: 9}

def nxt(seed):
    seed = (seed * 1103515245 + 12345) % 2147483648
    return seed, seed // 65536

def drawn(m, n, seed):
    grid = []
    for _ in range(m):
        row = []
        for _ in range(n):
            seed, r = nxt(seed); row.append(r % 6 + 1)
        grid.append(row)
    return grid, seed

def valid(grid):
    m, n = len(grid), len(grid[0])
    seen = {(0, 0)}; queue = [(0, 0)]
    while queue:
        r, c = queue.pop()
        if (r, c) == (m - 1, n - 1):
            return True
        open_ = DIRS[grid[r][c]]
        for k, (dr, dc, bit, opp) in enumerate([(-1,0,1,2),(1,0,2,1),(0,-1,4,8),(0,1,8,4)]):
            if open_ & bit:
                nr, nc = r + dr, c + dc
                if 0 <= nr < m and 0 <= nc < n and (nr, nc) not in seen and DIRS[grid[nr][nc]] & opp:
                    seen.add((nr, nc)); queue.append((nr, nc))
    return False

def harness(bigm):
    ex = [valid([[2,4,3],[6,5,2]]), valid([[1,2,1],[1,2,1]]), valid([[1,1,2]]), valid([[2],[2],[2],[2],[2],[2],[6]])]
    lines = [" ".join(str(e).lower() for e in ex)]
    seed = 42
    big, seed = drawn(bigm, bigm, seed)
    lines.append(f"{bigm} x {bigm} grid: {str(valid(big)).lower()}")
    seed = 1396; total = 0; check = 0
    for _ in range(2000):
        seed, r = nxt(seed); m = r % 8 + 1
        seed, r = nxt(seed); n = r % 8 + 1
        grid, seed = drawn(m, n, seed)
        got = 1 if valid(grid) else 0
        total += got; check = (check * 131 + got) % 1000000007
    lines.append(f"2000 random cases: total {total}, checksum {check}")
    return "\n".join(lines) + "\n"

for arm, bigm in [("has_valid_path", 300), ("has_valid_path_solution", 300), ("has_valid_path_brute", 60)]:
    (base / arm / "expected.out").write_text(harness(bigm))

seed = 1396; check = 0
for _ in range(200):
    grid, seed = drawn(201, 200, seed)
    for r in range(201):
        for c in range(200):
            grid[r][c] = 1
        if r % 2 == 0:
            if r > 0: grid[r][0] = 6
            if r < 200: grid[r][199] = 3
        else:
            grid[r][199] = 5
            if r < 200: grid[r][0] = 4
    check = (check * 131 + (1 if valid(grid) else 0)) % 1000000007
for arm in ["has_valid_path", "has_valid_path_solution"]:
    (base / "bench" / arm / "expected.out").write_text(f"1396 bench checksum {check}\n")

seed = 1396; check = 0
for _ in range(2000):
    seed, r = nxt(seed); m = r % 8 + 1
    seed, r = nxt(seed); n = r % 8 + 1
    grid, seed = drawn(m, n, seed)
    check = (check * 131 + (1 if valid(grid) else 0)) % 1000000007
(base / "differential" / "expected.out").write_text(f"2000 cases: checksum {check}, 14000 checks over 3 arms: 0 failures\n")
print("mirror done")
