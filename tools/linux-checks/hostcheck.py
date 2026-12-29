"""What the host does with the small test plug-in hostcheck.c. usage: hostcheck.py HELPER (see README.md)"""
import sys,os; sys.path.insert(0,os.path.dirname(os.path.abspath(__file__))); import driver; from driver import *
here=os.path.dirname(os.path.abspath(__file__))
out=os.path.join(here,'../../target/linux-checks'); out=os.path.realpath(out)
def run(helper):
    o=out+'/hostcheck-out'; shutil.rmtree(o,ignore_errors=True); os.makedirs(o+'/shm')
    h=Helper(os.path.abspath(helper),out+'/hostcheck',o,shm=o+'/shm'); d=h.ask({"op":"describe"}); print(' describe:',[e['manifest']['id'] for e in d['effects']],d['errors'])
    grey=lambda n: struct.pack('<4f',n/255,n/255,n/255,1.0)*(16*16)
    ids={'float':'ofx.test.hostcheck.float','byte':'ofx.test.hostcheck.byte'}
    k=[0]
    def go(which,mode,window=0,announce=0,frame=50,inst=None,fps=24.0,rng=(0,100),none_below=None,none_above=None,pad=False):
        driver.FPS=fps; k[0]+=1; inst=inst or k[0]; fl=[float(mode),float(window),float(announce)]
        if pad: h.ask({"op":"padding","effect":ids[which],"instance":inst,"time":frame/fps,"scale":1.0,"layer_size":[16,16],"flat":fl,"texts":[]})
        try: px=h.render(ids[which],fl,[],frame,clip=grey,instance=inst,w=16,h=16,frame_range=(rng[0]/fps,rng[1]/fps))
        except HelperError as e: return 'ERROR '+str(e)[:150]
        return [round(x,4) for x in floats(px)[:4]]
    n=lambda v: None if isinstance(v,str) else [round(x*255,2) for x in v[:3]]
    print(' straight output: want [.4,.2,.1,.5], got',go('float',0))
    print(' straight output 8-bit: want [.4,.2,.1,.5], got',go('byte',0))
    print(' IsIdentity two frames earlier: want frame 48, got',n(go('float',1))[0],'8-bit',n(go('byte',1))[0])
    print(' clipGetImage two frames earlier: want 48, got',n(go('float',2))[0],'asked',h.asked,'8-bit',n(go('byte',2)),'asked',h.asked)
    for w in ('float','byte'):
        for an in (0,1):
            for win in (3,8,12,20): v=n(go(w,3,win,an)); print(f' {w} window +-{win} announced={an}: largest error {v[0]} frames, refused {v[1]}, read {v[2]} of {2*win+1}; the helper asked for {len(h.asked)}')
    for fps in (24.0,30.0):
        for pad in (False,True): print(f' {fps:g} fps, layer source 0..100, padding asked first={pad}: clip range, duration =',[round(x*1000) for x in go("float",4,fps=fps,pad=pad)[:3]],'want [0, 99, 100]')
    print(' source range 20..60: ',[round(x*1000) for x in go("float",4,rng=(20,60))[:3]],'want [20, 59, 40]')
    print(' null write:',go('float',5)); print(' after it:',go('float',2))
    print(' close',h.close(),'left in /dev/shm',os.listdir(o+'/shm'))
run(sys.argv[1])
