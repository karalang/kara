#!/usr/bin/env python3
"""Python mirror for LeetCode #1438, the oracle for every expected.out here.

The arms' harnesses draw with the same LCG the kara sources use
(seed = (seed * 1103515245 + 12345) % 2**31, next = seed // 65536), so
running this prints each entry's expected output. Written 2026-12-11 in
this repo; there is no kara-katas entry for 1438 yet.
"""
from collections import deque


def longest_subarray(nums, limit):
    inc, dec = deque(), deque()  # indices, values rising / falling
    left = best = 0
    for right, x in enumerate(nums):
        while inc and nums[inc[-1]] >= x:
            inc.pop()
        inc.append(right)
        while dec and nums[dec[-1]] <= x:
            dec.pop()
        dec.append(right)
        while nums[dec[0]] - nums[inc[0]] > limit:
            if dec[0] == left:
                dec.popleft()
            if inc[0] == left:
                inc.popleft()
            left += 1
        best = max(best, right - left + 1)
    return best


def brute(nums, limit):
    best = 0
    for left in range(len(nums)):
        lo = hi = nums[left]
        for right in range(left, len(nums)):
            lo, hi = min(lo, nums[right]), max(hi, nums[right])
            if hi - lo > limit:
                break
            best = max(best, right - left + 1)
    return best


class Lcg:
    def __init__(self, seed):
        self.seed = seed

    def next(self):
        self.seed = (self.seed * 1103515245 + 12345) % 2147483648
        return self.seed // 65536

    def drawn(self, n, lo, hi):
        return [lo + self.next() % (hi - lo + 1) for _ in range(n)]


EXAMPLES = [([8, 2, 4, 7], 4), ([10, 1, 2, 4, 7, 2], 5),
            ([4, 2, 2, 2, 4, 4, 2, 2], 0), ([1], 0),
            ([1, 1000000000], 1000000000), ([5, 5, 5], 0)]


def arm_output(brute_arm=False):
    lines = [" ".join(str(longest_subarray(n, lim)) for n, lim in EXAMPLES)]
    rng = Lcg(1438)
    big = rng.drawn(100000, 1, 1000)
    wide = rng.drawn(100000, 1, 30000)
    if brute_arm:
        lines.append("first 2000 of 100000 numbers: %d %d %d" % (
            brute(big[:2000], 500), brute([7] * 2000, 0), brute(wide[:2000], 0)))
    else:
        lines.append("100000 numbers: %d %d %d" % (
            longest_subarray(big, 500), longest_subarray([7] * 100000, 0),
            longest_subarray(wide, 0)))
    total = check = 0
    for _ in range(2000):
        n = 1 + rng.next() % 40
        nums = rng.drawn(n, 1, 20)
        limit = rng.next() % 11
        best = longest_subarray(nums, limit)
        total += best
        check = (check * 131 + best) % 1000000007
    lines.append(f"2000 random cases: {total} in all, checksum {check}")
    return "\n".join(lines)


def bench_output():
    seed = 1438
    pool = []
    for _ in range(200000):
        seed = (seed * 1103515245 + 12345) % 2147483648
        pool.append(seed % 1000 + 1)
    check = 0
    for r in range(200):
        at = (check + r * 7919) % 100001
        check = (check * 131 + longest_subarray(pool[at:at + 100000], 500)) % 1000000007
    return f"200 windows of 100000 numbers: checksum {check}"


def differential_output():
    cases = list(EXAMPLES) + [([7], 0), ([1000000000, 1], 0),
                              ([3, 3, 3, 3], 0), ([1, 2, 3, 4, 5], 2)]
    rng = Lcg(14381)
    for _ in range(1490):
        n = 1 + rng.next() % 12
        cases.append((rng.drawn(n, 1, 15), rng.next() % 9))
    extras = rng.drawn(len(cases), 1, 15)
    check = 0
    for nums, limit in cases:
        star = longest_subarray(nums, limit)
        assert star == brute(nums, limit), (nums, limit)
        check = (check * 131 + star) % 1000000007
        check = (check * 131 + len(nums)) % 1000000007
        check = (check * 131 + limit) % 1000000007
    checks = len(cases) * 3 * 6
    return f"{len(cases)} cases: checksum {check}, {checks} checks over 3 arms: 0 failures"


if __name__ == "__main__":
    print("== longest_subarray / longest_subarray_solution")
    print(arm_output())
    print("== longest_subarray_brute")
    print(arm_output(brute_arm=True))
    print("== bench")
    print(bench_output())
    print("== differential")
    print(differential_output())
