#!/usr/bin/env python3
"""Python mirror for kata 1804 (Implement Trie II).

Replicates the kara harnesses' LCG and operation sequences exactly, using a
literal multiset model, and prints/writes every expected.out beside it.
"""
import pathlib
from collections import Counter

ROOT = pathlib.Path(__file__).parent
MOD = 1000000007

class Lcg:
    def __init__(self, seed): self.seed = seed
    def next(self):
        self.seed = (self.seed * 1103515245 + 12345) % 2147483648
        return self.seed // 65536

def drawn_word(rng, alpha, maxlen=6):
    letters = "abcdefghijklmnopqrstuvwxyz"
    n = 1 + rng.next() % maxlen
    return "".join(letters[rng.next() % alpha] for _ in range(n))

class Model:
    def __init__(self): self.words = Counter(); self.prefixes = Counter()
    def insert(self, w):
        self.words[w] += 1
        for i in range(1, len(w) + 1): self.prefixes[w[:i]] += 1
    def erase(self, w):
        self.words[w] -= 1
        for i in range(1, len(w) + 1): self.prefixes[w[:i]] -= 1
    def equal(self, w): return self.words.get(w, 0)
    def prefix(self, p): return self.prefixes.get(p, 0)

def example():
    t = Model(); t.insert("apple"); t.insert("apple")
    a = [t.equal("apple"), t.prefix("app"), t.equal("app")]
    t.erase("apple")
    b = [t.equal("apple"), t.prefix("app")]
    return " ".join(map(str, a)) + " | " + " ".join(map(str, b))

def big(n_insert, n_count, n_erase, label):
    rng = Lcg(42); words = [drawn_word(rng, 5) for _ in range(20000)]
    t = Model()
    for w in words[:n_insert]: t.insert(w)
    total = sum(t.prefix(words[i]) for i in range(n_count))
    for i in range(n_erase): t.erase(words[i])
    left = sum(t.prefix(c) for c in "abcde")
    return f"{label}: prefix total {total}, left {left}"

def random_sequences():
    rng = Lcg(1804); check = 0; answers = 0
    for _ in range(2000):
        t = Model(); present = []
        for _ in range(40):
            kind = rng.next() % 4
            if kind == 0 or not present:
                w = drawn_word(rng, 3); t.insert(w); present.append(w)
            elif kind == 1:
                w = drawn_word(rng, 3)
                check = (check * 131 + t.equal(w)) % MOD; answers += 1
            elif kind == 2:
                w = drawn_word(rng, 3)
                check = (check * 131 + t.prefix(w)) % MOD; answers += 1
            else:
                idx = rng.next() % len(present); w = present[idx]
                t.erase(w); present[idx] = present[-1]; present.pop()
    return f"2000 random sequences: {answers} answers, checksum {check}"

def bench():
    rng = Lcg(1804)
    words = [drawn_word(rng, 8, maxlen=10) for _ in range(100000)]
    t = Model()
    for w in words: t.insert(w)
    check = 0
    for w in words: check = (check * 131 + t.prefix(w)) % MOD
    for i in range(50000): t.erase(words[i])
    for i in range(50000, 100000): check = (check * 131 + t.equal(words[i])) % MOD
    return f"100000 words inserted, counted, half erased: checksum {check}"

def differential():
    rng = Lcg(18041); check = 0; checks = 0
    for _ in range(800):
        model = []
        for _ in range(30):
            kind = rng.next() % 4
            if kind == 0 or not model:
                model.append(drawn_word(rng, 3, maxlen=5))
            elif kind == 3:
                idx = rng.next() % len(model)
                model[idx] = model[-1]; model.pop()
            else:
                w = drawn_word(rng, 3, maxlen=5)
                eq = sum(1 for x in model if x == w)
                pr = sum(1 for x in model if x.startswith(w))
                checks += 4
                check = (check * 131 + eq * 7 + pr) % MOD
        drawn_word(rng, 3, maxlen=5)  # probe draw
        checks += 1 + 3 + 6
    return f"800 cases: checksum {check}, {checks} checks over 3 arms: 0 failures"

if __name__ == "__main__":
    ex, rnd = example(), random_sequences()
    outs = {
        "trie": [ex, big(20000, 20000, 10000, "20000 words"), rnd],
        "trie_solution": [ex, big(20000, 20000, 10000, "20000 words"), rnd],
        "trie_brute": [ex, big(2000, 2000, 1000, "first 2000 of 20000 words"), rnd],
        "bench/trie": [bench()],
        "bench/trie_solution": [bench()],
        "differential": [differential()],
    }
    for rel, lines in outs.items():
        p = ROOT / rel / "expected.out"
        p.write_text("\n".join(lines) + "\n")
        print(rel, "->", " / ".join(lines))
