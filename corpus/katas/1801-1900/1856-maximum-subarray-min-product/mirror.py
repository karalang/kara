#!/usr/bin/env python3
"""Python mirror/oracle for kata 1856 (Maximum Subarray Min-Product).

Replicates the kara harness LCG exactly and generates every expected.out
in this directory. Bench checksum: 50 windows of 200000 numbers (values
1..100, seed 1856, offset from checksum) -> 961706922.
"""
MOD = 1000000007

def solve_stack(nums):
    n = len(nums); pre = [0]*(n+1)
    for i, v in enumerate(nums): pre[i+1] = pre[i]+v
    left = [-1]*n; right = [n]*n; st = []
    for i in range(n):
        while st and nums[st[-1]] >= nums[i]: st.pop()
        left[i] = st[-1] if st else -1; st.append(i)
    st = []
    for i in range(n-1, -1, -1):
        while st and nums[st[-1]] > nums[i]: st.pop()
        right[i] = st[-1] if st else n; st.append(i)
    return max(nums[i]*(pre[right[i]]-pre[left[i]+1]) for i in range(n)) % MOD

def solve_dc(nums):
    pre = [0]
    for v in nums: pre.append(pre[-1]+v)
    def rec(lo, hi):
        if lo >= hi: return 0
        mi = min(range(lo, hi), key=lambda i: (nums[i], abs(2*i-(lo+hi))))
        return max(nums[mi]*(pre[hi]-pre[lo]), rec(lo, mi), rec(mi+1, hi))
    return rec(0, len(nums)) % MOD

def solve_brute(nums):
    best = 0
    for i in range(len(nums)):
        s = 0; m = 10**18
        for j in range(i, len(nums)):
            s += nums[j]; m = min(m, nums[j]); best = max(best, m*s)
    return best % MOD

class LCG:
    def __init__(s, seed): s.seed = seed
    def next(s):
        s.seed = (s.seed*1103515245+12345) % 2147483648
        return s.seed//65536
    def drawn(s, n, lo, hi): return [lo+s.next() % (hi-lo+1) for _ in range(n)]

if __name__ == "__main__":
    rng = LCG(1856); pool = rng.drawn(400000, 1, 100); check = 0
    for _ in range(50):
        off = check % 200000
        check = (check*131 + solve_stack(pool[off:off+200000])) % MOD
    print(f"50 windows of 200000 numbers: checksum {check}")
