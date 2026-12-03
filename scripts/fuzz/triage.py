import json,collections,sys
c=collections.Counter()
for l in open(sys.argv[1]):
    d=json.loads(l)
    if d['kind']!='diff':
        c[(d['kind'],)]+=1
        if d['kind']!='crash': print(d['seed'],d['kind'],d.get('lane'),d.get('stderr','')[:300])
        continue
    L=d['lanes']; outs={k:v['stdout'].splitlines() for k,v in L.items()}
    base=outs['mir-interp']; diffs=set()
    for k,o in outs.items():
        for a,b in zip(base,o):
            if a!=b: diffs.add((k,a,b))
        if len(o)!=len(base) or L[k]['exit']!=L['mir-interp']['exit']: diffs.add((k,'len/exit',str(L[k]['exit'])+' '+L[k]['stderr'][:160].replace('\n',' ')))
    zero_only=all(x[1].replace('-0.0','0.0')==x[2].replace('-0.0','0.0') for x in diffs)
    c['diff-zero' if zero_only else 'diff-other']+=1
    if not zero_only: print(d['seed'], sorted(diffs)[:5])
print(c)
