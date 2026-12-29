"""What the host does with state.c, a plug-in that keeps state. usage: statecheck.py FIRST_HELPER HELPER...
Every helper is also started with the description cache FIRST_HELPER left. See README.md."""
import sys,os; here=os.path.dirname(os.path.abspath(__file__)); sys.path.insert(0,here); from driver import *
out=os.path.join(here,'../../target/linux-checks'); out=os.path.realpath(out)
src=struct.pack('<4f',.5,.5,.5,1)*256; o=out+'/statecheck-out'
def start(helper,fresh=True):
    if fresh: shutil.rmtree(o,ignore_errors=True)
    os.makedirs(o+'/shm',exist_ok=True)
    h=Helper(os.path.abspath(helper),out+'/state',o,shm=o+'/shm'); return h,h.ask({"op":"describe"})['effects'][0]['manifest']
def controls(m): return [p['type'] for p in m['params'] if p['id']=='look'] or 'no control'
for helper in sys.argv[1:]:
    print(helper)
    h,m=start(helper); fl,tx,at=defaults(m,16,16)
    def r(i,n,fl,rng=(0,4)): return [round(x,3) for x in floats(h.render(m['id'],fl,tx,n,clip=lambda n:src,instance=i,w=16,h=16,frame_range=rng))[:4]]
    on=list(fl); on[at['bake']]=1.0
    r(1,5,fl); a=r(1,5,on); b=r(1,6,on,(0,3.5)); c=r(1,7,on,(0,3.5))
    print('  [baked, analysis, instances/100]: pressed',a[:3],'| length 4 s to 3.5 s',b[:3],'| next frame',c[:3],'  want the same three times')
    s=list(fl); s[at['straight']]=1.0; sb=list(s); sb[at['bake']]=1.0
    print('  straight, no button: ',r(2,5,s),'  want [0.4, 0.4, 0.4, 0.5]')
    r(3,5,sb); print('  straight, button on at the first render, frame 2:',r(3,6,sb),'  want [0.4, 0.4, 0.4, 0.5]')
    print('  close',h.close(),'left in /dev/shm',os.listdir(o+'/shm'))
    h,_=start(sys.argv[1]); h.close(); h,m=start(helper,False); print('  choice with the cache of the first helper:',controls(m)); h.close()
    h,m=start(helper); print('  choice with a new cache:',controls(m)); h.close()
shutil.rmtree(o,ignore_errors=True)
