#!/usr/bin/env python3
"""Mirror for kata 1393: replicates the LCG harnesses, writes expected.out."""
import pathlib
base = pathlib.Path(__file__).parent

def nxt(seed):
    seed = (seed * 1103515245 + 12345) % 2147483648
    return seed, seed // 65536

class Sys:
    def __init__(self):
        self.open = {}
        self.routes = {}
    def check_in(self, id, station, t):
        self.open[id] = (station, t)
    def check_out(self, id, station, t):
        frm, start = self.open.pop(id)
        total, count = self.routes.get((frm, station), (0, 0))
        self.routes[(frm, station)] = (total + t - start, count + 1)
    def avg(self, frm, to):
        total, count = self.routes[(frm, to)]
        return total / count

def scaled(avg):
    return int(avg * 1000.0 + 0.5)

def harness(bign):
    sys = Sys()
    sys.check_in(45, 1, 3); sys.check_in(32, 2, 8); sys.check_in(27, 1, 10)
    sys.check_out(45, 3, 15); sys.check_out(27, 3, 20); sys.check_out(32, 4, 22)
    a = scaled(sys.avg(1, 3)); b = scaled(sys.avg(2, 4))
    sys.check_in(10, 1, 24); c = scaled(sys.avg(1, 3))
    sys.check_out(10, 3, 38); d = scaled(sys.avg(1, 3))
    lines = [f"{a} {b} {c} {d}"]
    seed = 42; big = Sys(); t = 0; check = 0
    for i in range(bign):
        id = i % 1000
        seed, r = nxt(seed); frm = r % 20 + 1
        seed, r = nxt(seed); to = r % 20 + 1
        seed, r = nxt(seed); t += r % 5 + 1
        big.check_in(id, frm, t)
        seed, r = nxt(seed); t += r % 20 + 1
        big.check_out(id, to, t)
        if i % 100 == 99:
            check = (check * 131 + scaled(big.avg(frm, to))) % 1000000007
    lines.append(f"{bign} trips: {check}")
    seed = 1393; total_check = 0
    for _ in range(2000):
        sys = Sys(); t = 0; check = 0
        for i in range(40):
            id = i % 7
            seed, r = nxt(seed); frm = r % 5 + 1
            seed, r = nxt(seed); to = r % 5 + 1
            seed, r = nxt(seed); t += r % 5 + 1
            sys.check_in(id, frm, t)
            seed, r = nxt(seed); t += r % 20 + 1
            sys.check_out(id, to, t)
            check = (check * 131 + scaled(sys.avg(frm, to))) % 1000000007
        total_check = (total_check * 131 + check) % 1000000007
    lines.append(f"2000 random cases: checksum {total_check}")
    return "\n".join(lines) + "\n"

for arm, bign in [("underground_system", 100000), ("underground_system_solution", 20000), ("underground_system_brute", 2000)]:
    (base / arm / "expected.out").write_text(harness(bign))

seed = 1393; check = 0
for _ in range(20):
    sys = Sys(); t = 0
    for i in range(100000):
        id = i % 10000
        seed, r = nxt(seed); frm = r % 100 + 1
        seed, r = nxt(seed); to = r % 100 + 1
        seed, r = nxt(seed); t += r % 5 + 1
        sys.check_in(id, frm, t)
        seed, r = nxt(seed); t += r % 20 + 1
        sys.check_out(id, to, t)
        if i % 100 == 99:
            check = (check * 131 + scaled(sys.avg(frm, to))) % 1000000007
for arm in ["underground_system", "underground_system_solution"]:
    (base / "bench" / arm / "expected.out").write_text(f"1393 bench checksum {check}\n")

seed = 1393; check = 0
for _ in range(500):
    sys = Sys(); now = 0
    for i in range(40):
        id = i % 7
        seed, r = nxt(seed); frm = r % 5 + 1
        seed, r = nxt(seed); to = r % 5 + 1
        seed, r = nxt(seed); now += r % 5 + 1
        sys.check_in(id, frm, now)
        seed, r = nxt(seed); now += r % 20 + 1
        sys.check_out(id, to, now)
        check = (check * 131 + scaled(sys.avg(frm, to))) % 1000000007
(base / "differential" / "expected.out").write_text(f"500 cases: checksum {check}, 60000 checks over 3 arms: 0 failures\n")
print("mirror done")
