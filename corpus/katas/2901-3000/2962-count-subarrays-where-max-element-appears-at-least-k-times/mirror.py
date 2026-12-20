#!/usr/bin/env python3
"""Python mirror for kata 2962: generates every expected.out."""
import pathlib
base = pathlib.Path(__file__).parent

def count(nums, k):
    mx = max(nums); ans = cnt = left = 0; n = len(nums)
    for right in range(n):
        if nums[right] == mx: cnt += 1
        while cnt >= k:
            ans += n - right
            if nums[left] == mx: cnt -= 1
            left += 1
    return ans

class Lcg:
    def __init__(self, seed): self.seed = seed
    def next(self):
        self.seed = (self.seed * 1103515245 + 12345) % 2147483648
        return self.seed // 65536
    def drawn(self, n, hi):
        return [self.next() % hi + 1 for _ in range(n)]

def harness(bign):
    lines = [f"{count([1,3,2,3,3],2)} {count([1,4,2,1],3)} {count([1],1)} {count([2,2,2],2)}"]
    rng = Lcg(42)
    lines.append(f"{bign} numbers: {count(rng.drawn(bign,100),10)}")
    rng = Lcg(2962); check = total = 0
    for _ in range(2000):
        n = rng.next() % 30 + 1
        nums = rng.drawn(n, 5)
        k = rng.next() % 4 + 1
        got = count(nums, k); total += got
        check = (check * 131 + got) % 1000000007
    lines.append(f"2000 random cases: total {total}, checksum {check}")
    return "\n".join(lines) + "\n"

def bench():
    rng = Lcg(2962)
    pool = rng.drawn(400000, 100)
    check = 0
    for w in range(50):
        off = (w * 7919) % 200000
        check = (check * 131 + count(pool[off:off+200000], 20)) % 1000000007
    return f"2962 bench checksum {check}\n"

def differential():
    rng = Lcg(2962); check = 0
    for _ in range(2000):
        n = rng.next() % 14 + 1
        nums = rng.drawn(n, 5)
        k = rng.next() % 4 + 1
        check = (check * 131 + count(nums, k)) % 1000000007
    return f"2000 cases: checksum {check}, 16000 checks over 3 arms: 0 failures\n"

for name, bign in [("count_subarrays",100000),("count_subarrays_solution",100000),("count_subarrays_brute",3000)]:
    (base/name/"expected.out").write_text(harness(bign))
for name in ["count_subarrays","count_subarrays_solution"]:
    (base/"bench"/name/"expected.out").write_text(bench())
(base/"differential"/"expected.out").write_text(differential())
print("mirror done")
