#!/usr/bin/env python3
"""Python mirror/oracle for kata 1483 (Kth Ancestor of a Tree Node).

Replicates the kara harness LCG exactly; generates every expected.out in
this directory. Bench checksum: 200000 skewed-tree nodes, 1000000 queries,
seed 1483 -> 566921301.
"""
MOD = 1000000007

class LCG:
    def __init__(s, seed): s.seed = seed
    def next(s):
        s.seed = (s.seed*1103515245+12345) % 2147483648
        return s.seed//65536

def climb(parent, node, k):
    while k > 0 and node != -1:
        node = parent[node]; k -= 1
    return node
