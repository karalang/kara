#!/usr/bin/env python3
"""Python mirror for kata 1425 (Constrained Subsequence Sum).

Replicates the kara harnesses' LCG exactly and writes every expected.out.
"""
import pathlib
from collections import deque

ROOT = pathlib.Path(__file__).parent
MOD = 1000000007

class Lcg:
    def __init__(self, seed): self.seed = seed
    def next(self):
        self.seed = (self.seed * 1103515245 + 12345) % 2147483648
        return self.seed // 65536

def drawn(rng, n, lo, hi):
    return [lo + rng.next() % (hi - lo + 1) for _ in range(n)]

def solve(nums, k):
    dp = [0] * len(nums)
    dq = deque()
    best = nums[0]
    for i, v in enumerate(nums):
        while dq and dq[0] < i - k:
            dq.popleft()
        prev = max(0, dp[dq[0]]) if dq else 0
        dp[i] = v + prev
        best = max(best, dp[i])
        while dq and dp[dq[-1]] <= dp[i]:
            dq.pop()
        dq.append(i)
    return best

def examples():
    cases = [([10,2,-10,5,20],2),([-1,-2,-3],1),([10,-2,-10,-5,20],2),
             ([5],1),([-5,10],1),([1,-1,1],1)]
    return " ".join(str(solve(n,k)) for n,k in cases)

def big(n):
    rng = Lcg(42)
    big = drawn(rng, 100000, -100, 100)
    neg = [-5] * 100000
    pos = drawn(rng, 100000, 1, 100)
    label = "100000 numbers" if n == 100000 else f"first {n} of 100000 numbers"
    return (f"{label}: {solve(big[:n],100)} {solve(neg[:n],10)} "
            f"{solve(pos[:n],1)}")

def random_cases():
    rng = Lcg(1425); check = 0; total = 0
    for _ in range(2000):
        n = 1 + rng.next() % 30
        nums = drawn(rng, n, -10, 10)
        k = 1 + rng.next() % 5
        got = solve(nums, k)
        total += got
        check = (check * 131 + got + 1000) % MOD
    return f"2000 random cases: total {total}, checksum {check}"

def bench():
    rng = Lcg(1425)
    pool = [-100 + rng.next() % 201 for _ in range(400000)]
    check = 0
    for _ in range(50):
        offset = check % 200000
        got = solve(pool[offset:offset+200000], 1000)
        check = (check * 131 + got + 100000) % MOD
    return f"50 windows of 200000 numbers: checksum {check}"

def differential():
    cases = [([10,2,-10,5,20],2),([-1,-2,-3],1),([10,-2,-10,-5,20],2),
             ([5],1),([-5,-1,-9],2),([3,-1,3,-1,3],1)]
    rng = Lcg(14251)
    for _ in range(1494):
        n = 1 + rng.next() % 14
        nums = [-10 + rng.next() % 21 for _ in range(n)]
        k = 1 + rng.next() % 6
        cases.append((nums, k))
    check = 0
    for nums, k in cases:
        rng.next()  # appended-element draw in the kara harness
        check = (check * 131 + solve(nums, k) + 1000) % MOD
    return f"{len(cases)} cases: checksum {check}, {len(cases)*6} checks over 3 arms: 0 failures"

if __name__ == "__main__":
    ex, rnd = examples(), random_cases()
    outs = {
        "constrained_subset_sum": [ex, big(100000), rnd],
        "constrained_subset_sum_solution": [ex, big(100000), rnd],
        "constrained_subset_sum_brute": [ex, big(5000), rnd],
        "bench/constrained_subset_sum": [bench()],
        "bench/constrained_subset_sum_solution": [bench()],
        "differential": [differential()],
    }
    for rel, lines in outs.items():
        (ROOT / rel / "expected.out").write_text("\n".join(lines) + "\n")
        print(rel, "->", " / ".join(lines))
