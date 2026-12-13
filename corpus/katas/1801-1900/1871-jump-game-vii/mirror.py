#!/usr/bin/env python3
"""Python mirror/oracle for kata 1871 (Jump Game VII).

Replicates the kara harness LCG exactly; generates every expected.out in
this directory. Bench checksum: 200 strings of 100000 chars (30% ones,
minJump 2, maxJump 1000, seed 1871) -> 525564013.
"""
MOD = 1000000007

class LCG:
    def __init__(s, seed): s.seed = seed
    def next(s):
        s.seed = (s.seed*1103515245+12345) % 2147483648
        return s.seed//65536
    def string(s, n, one_pct):
        return "".join('1' if s.next() % 100 < one_pct else '0' for _ in range(n))

def solve(s, mn, mx):
    n = len(s)
    if s[-1] == '1': return False
    reach = [False]*n; reach[0] = True; pre = [0]*(n+1)
    for i in range(n):
        if i > 0 and s[i] == '0':
            lo = max(0, i-mx); hi = i-mn
            if hi >= lo and pre[hi+1]-pre[lo] > 0: reach[i] = True
        pre[i+1] = pre[i] + (1 if reach[i] else 0)
    return reach[-1]
