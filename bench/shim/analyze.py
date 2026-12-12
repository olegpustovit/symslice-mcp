import json, statistics as st, sys
r=json.load(open(sys.argv[1]))
rows=[dict(x, inst=k) for k,v in r.items() for x in v]
ok=[x for x in rows if x['same_stdout'] and x['same_stderr'] and x['exit_real']==x['exit_shim']]
bad=[x for x in rows if x not in ok]
print('commands',len(rows),'instances',len(r),'pass',len(ok),'fail',len(bad))
for x in bad[:30]:
    print('FAIL',x['inst'],x['exit_real'],x['exit_shim'],x['same_stdout'],x['same_stderr'],repr(x['command'][:160]), x.get('stderr_sample','')[:200])
h=[x for x in rows if x['headers']>0]
print('with headers',len(h),'header lines',sum(x['headers'] for x in rows))
br=sum(x['bytes_real'] for x in rows); bs=sum(x['bytes_shim'] for x in rows)
print('bytes real',br,'shim',bs, 'extra %.1f%%'%(100*(bs-br)/br))
def q(v,p): v=sorted(v); return v[min(len(v)-1,int(p*len(v)))]
for name,sub in [('all',rows),('headers',h),('no headers',[x for x in rows if x['headers']==0])]:
    rr=[x['real_s']*1000 for x in sub]; ss=[x['shim_s']*1000 for x in sub]; d=[(x['shim_s']-x['real_s'])*1000 for x in sub]
    print(name,len(sub),'real med %.1f p90 %.1f | shim med %.1f p90 %.1f | delta med %.1f p90 %.1f max %.1f'%(st.median(rr),q(rr,.9),st.median(ss),q(ss,.9),st.median(d),q(d,.9),max(d)))
exits={}
for x in rows: exits[x['exit_real']]=exits.get(x['exit_real'],0)+1
print('exit codes',exits)
