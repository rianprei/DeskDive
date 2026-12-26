#!/usr/bin/env python3
"""Frente6 wake battery: Piper audio -> faithful VoiceGate sim -> STT (separate port).
Policies: base (early250/commit600) vs opt (snapshot@voiced900ms wake-check +
early150/adaptive commit350-if-clean else600). A/B interleaved per utterance.
Timeline model mirrors src/models/speech/openai.rs segments()+Transcriber:
early speculative STT runs while audio continues; Final at commit reuses early
text if done, else waits for it. Snapshot (opt) only sets t_wake (partial wake),
final command still waits for commit STT."""
import io, json, math, os, statistics, subprocess, sys, time, urllib.request, uuid, wave
import numpy as np

ROOT=os.environ.get('WAKE_BATTERY_DIR','/tmp/wake-battery'); AUDIO=f'{ROOT}/audio'
HOME=os.path.expanduser('~')
PIPER=f'{HOME}/.local/share/deskdive-tts/venv/bin/piper'
VOICES={v:f'{HOME}/.local/share/deskdive-tts/voices/pt_BR-{v}-medium.onnx' for v in ('faber','cadu')}
STT={'base':'http://127.0.0.1:20141/v1/audio/transcriptions','opt':'http://127.0.0.1:20142/v1/audio/transcriptions'}
RATE=16000; BLOCK=320
POS=['DeskDive, abre o navegador','DeskDive, que horas são','DeskDive, tira um print','DeskDive, resume isso aqui','DeskDive, para']
NEG=['Desculpe, abre o navegador','Desk dive, abre o navegador','Desce aqui, por favor','Desde quando isso funciona','Hoje o dia está bonito e vamos trabalhar','Abre o navegador agora','Obrigado pela ajuda de ontem','Escreve isso aqui para mim']

def piper(text,voice,speed,path):
    if os.path.exists(path): return
    subprocess.run([PIPER,'--model',VOICES[voice],'--length-scale',str(1.0/speed),'--output-file',path],
                   input=(text+'.\n').encode(),check=True,capture_output=True)

def load16(path,gain_db=0.0):
    with wave.open(path) as w:
        raw=w.readframes(w.getnframes()); rate=w.getframerate()
    x=np.frombuffer(raw,dtype='<i2').astype(np.float32)/32768.0
    if rate!=RATE:
        import soxr; x=soxr.resample(x,rate,RATE,quality='HQ')
    x=x*(10**(gain_db/20.0))
    head=np.zeros(int(0.300*RATE),dtype=np.float32); tail=np.zeros(int(1.600*RATE),dtype=np.float32)
    return np.clip(np.concatenate([head,x,tail]),-1,1)

def block_level(b):
    nz=np.nonzero(b)[0]
    if len(nz)==0: return 0.0,len(b)
    first=int(nz[0]); last=int(nz[-1]); sig=b[first:last+1].astype(np.float64)
    return float(np.sqrt(np.mean(sig*sig))), len(b)-last-1

class Gate:
    # faithful port of VoiceGate + segments() timing (controlled policy)
    def __init__(self,pol):
        self.pol=pol; self.floor=160.0; self.pre=[]; self.pending=0
        self.in_speech=False; self.quiet=0; self.samples=[]; self.voiced=0
        self.spec=False; self.snap_done=False; self.events=[]; self.pos=0
        self.peak=0.0; self.quiet_peak=0.0
    def isolated(self): return self.pending!=0 and self.pending==len(self.pre)
    def starts(self,block,level):
        loud=level>=3.0*self.floor
        if (loud and self.pending!=0) or (level==0.0 and self.isolated()):
            self.pending=0; return True
        self.pending=len(block) if loud else 0
        if (not loud) or level<=512.0:
            a=0.40 if level>self.floor else 0.05
            self.floor=min(512.0,max(160.0,self.floor+a*(level-self.floor)))
        cap=RATE//10+BLOCK
        self.pre=(self.pre+list(block))[-cap:]
        return False
    def silence_needed(self):
        p=self.pol
        if p.get('adaptive') and self.voiced>=int(0.400*RATE) and self.peak>=8*self.floor and self.quiet_peak<=1.5*self.floor:
            return int(p['fast_ms']*16)
        return int(p['silence_ms']*16)
    def run(self,x):
        pcm=(x*32767).astype(np.int64)
        early=int(self.pol['early_ms']*16); minimum=int(0.100*RATE)
        for off in range(0,len(pcm),BLOCK):
            block=pcm[off:off+BLOCK]; self.pos+=len(block)
            level,padding=block_level(block)
            if not self.in_speech:
                pending=self.pending
                if not self.starts(block,level):
                    self.quiet=padding; continue
                self.voiced=pending; self.samples=list(self.pre); self.pre=[]
                self.peak=level; self.quiet_peak=0.0; self.snap_done=False
            self.samples.extend(block.tolist())
            if level<2.0*self.floor:
                self.quiet+=len(block); self.quiet_peak=max(self.quiet_peak,level)
            else:
                self.voiced+=len(block)-padding; self.quiet=padding; self.quiet_peak=0.0
                self.peak=max(self.peak,level)
                if self.spec:
                    self.events.append((self.pos,'retract',None)); self.spec=False
            # snapshot wake-check while still speaking (opt only)
            snap=self.pol.get('snapshot_voiced_ms')
            if snap and not self.snap_done and self.quiet==0 and self.voiced>=int(snap*16):
                self.snap_done=True
                self.events.append((self.pos,'snapshot',np.array(self.samples,dtype=np.int64)))
            pause=self.quiet>=self.silence_needed()
            self.in_speech=not pause
            if pause:
                keep=min(self.quiet,RATE//10,len(self.samples))
                if len(self.samples)>self.quiet and self.voiced>=minimum:
                    self.events.append((self.pos,'commit',np.array(self.samples,dtype=np.int64)))
                elif self.spec:
                    self.events.append((self.pos,'retract',None))
                self.pre=self.samples[len(self.samples)-keep:] if keep else []
                self.samples=[]; self.spec=False; self.voiced=0
            elif not self.spec and self.quiet>=early and self.voiced>=minimum and len(self.samples)>self.quiet:
                self.spec=True
                self.events.append((self.pos,'early',np.array(self.samples,dtype=np.int64)))
        return self.events

def wav_bytes(samples_i64):
    pcm=np.clip(samples_i64,-32768,32767).astype('<i2')
    buf=io.BytesIO()
    with wave.open(buf,'wb') as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(RATE); w.writeframes(pcm.tobytes())
    return buf.getvalue()

def stt(samples,url):
    boundary=uuid.uuid4().hex; body=b''
    for name,val in [('model','whisper-1'),('language','pt')]:
        body+=f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{val}\r\n'.encode()
    body+=f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="audio.wav"\r\nContent-Type: audio/wav\r\n\r\n'.encode()
    body+=wav_bytes(samples)+f'\r\n--{boundary}--\r\n'.encode()
    req=urllib.request.Request(url,data=body,headers={'Content-Type':f'multipart/form-data; boundary={boundary}'})
    t=time.perf_counter()
    with urllib.request.urlopen(req,timeout=120) as r: out=json.loads(r.read())
    return out.get('text',''), (time.perf_counter()-t)*1000

# wake gate replica (leading fuzzy / greeting+name / exact prefix), word=deskdive
HELLO={'hey','hei','hej','he','hi','hai','ey','hallo','hello','hell','ok','okay','oi','ola','opa','eai','alo'}
def norm(tok):
    m=str.maketrans('áàâãäéèêëíìîïóòôõöúùûüçñ','aaaaaeeeeiiiiooooouuuucn')
    return ''.join(c for c in tok.lower().translate(m) if c.isalnum())
def fold(w):
    w=w.replace('sch','s').replace('ey','ai').replace('ei','ai').replace('y','ai').replace('c','k')
    w=w.replace('v','f').replace('w','f')
    while w.endswith(('e','r')): w=w[:-1]
    return w[1:] if w.startswith('s') and len(w)-1>=4 else w
def dist(a,b):
    row=list(range(len(b)+1))
    for i,ca in enumerate(a,1):
        prev=row[0]; row[0]=i
        for j,cb in enumerate(b,1):
            cur=row[j]; row[j]=min(row[j]+1,row[j-1]+1,prev+(ca!=cb)); prev=cur
    return row[len(b)]
def is_name(w):
    name=fold('deskdive'); f=fold(w)
    return abs(len(f)-len(name))<=2 and dist(f,name)<=2
def wake_match(text):
    toks=[norm(t) for t in text.split() if norm(t)]
    if not toks: return False
    if toks[0]=='deskdive': return True
    for i,t in enumerate(toks):
        if t in HELLO and i+1<len(toks) and (is_name(toks[i+1]) or (i+2<len(toks) and is_name(toks[i+1]+toks[i+2]))):
            return True
    if len(toks[0])>=6 and (is_name(toks[0]) or (len(toks)>1 and is_name(toks[0]+toks[1]))):
        return True
    return False

POLICIES={
 'base':{'early_ms':250,'silence_ms':600},
 'opt':{'early_ms':150,'silence_ms':600,'adaptive':True,'fast_ms':350,'snapshot_voiced_ms':900},
}

def evaluate(x,pol,url):
    """Return dict with event times (ms from audio start) and STT latencies/texts.
    STT calls: snapshot (opt), early-or-commit. Caller interleaves policies."""
    ev=Gate(pol).run(x)
    # first utterance only for wake metrics; count commits for split detection
    commits=[e for e in ev if e[1]=='commit']
    res={'commits':len(commits),'events':[(round(p/16),k) for p,k,_ in ev]}
    snap=next((e for e in ev if e[1]=='snapshot'),None)
    if snap:
        txt,lat=stt(snap[2],url); res.update(snap_t=snap[0]/16,snap_lat=lat,snap_text=txt,
                                         t_wake_snap=(snap[0]/16+lat) if wake_match(txt) else None)
    # effective early: last early before first commit, not retracted after it
    eff=None
    for e in ev:
        if e[1]=='early': eff=e
        elif e[1]=='retract': eff=None
        elif e[1]=='commit': break
    if commits:
        ct=commits[0][0]/16; res['t_commit']=ct
        if eff:
            txt,lat=stt(eff[2],url); res.update(early_t=eff[0]/16,early_lat=lat,text=txt,
                                            t_final=max(ct,eff[0]/16+lat))
        else:
            txt,lat=stt(commits[0][2],url); res.update(early_t=None,early_lat=lat,text=txt,t_final=ct+lat)
        res['wake']=wake_match(res['text'])
        res['t_wake']=res.get('t_wake_snap') or (res['t_final'] if res['wake'] else None)
    else:
        res.update(text='',wake=False,t_final=None,t_wake=res.get('t_wake_snap'))
    return res

def build_items():
    os.makedirs(AUDIO,exist_ok=True)
    items=[]
    for i,phrase in enumerate(POS):
        for v in VOICES:
            for speed,gain in [(0.9,0),(1.0,0),(1.0,-12)]:
                p=f'{AUDIO}/pos{i}_{v}_{speed}.wav'; piper(phrase,v,speed,p)
                items.append(dict(kind='pos',phrase=phrase,voice=v,speed=speed,gain=gain,path=p))
    for i,phrase in enumerate(NEG):
        for v in VOICES:
            p=f'{AUDIO}/neg{i}_{v}.wav'; piper(phrase,v,1.0,p)
            items.append(dict(kind='neg',phrase=phrase,voice=v,speed=1.0,gain=0,path=p))
    # FN extras: quiet (-18dB) and glued fast wake
    for v in VOICES:
        p=f'{AUDIO}/pos0_{v}_1.0.wav'
        items.append(dict(kind='fn',phrase=POS[0]+' [quiet-18]',voice=v,speed=1.0,gain=-18,path=p))
        p2=f'{AUDIO}/glued_{v}.wav'; piper('DeskDive abre o navegador',v,1.1,p2)
        items.append(dict(kind='fn',phrase='DeskDive abre o navegador [glued]',voice=v,speed=1.1,gain=0,path=p2))
    return items

def speech_start_ms(x):
    idx=np.nonzero(np.abs(x)>0.02)[0]
    return (idx[0]/16) if len(idx) else 300.0

def pct(vals,q):
    vals=sorted(vals); return vals[min(len(vals)-1,int(q*len(vals)))] if vals else None

def main():
    items=build_items(); print(f'items={len(items)} load={os.getloadavg()}',flush=True)
    rows=[]
    for n,it in enumerate(items):
        x=load16(it['path'],it['gain']); t0=speech_start_ms(x)
        order=['base','opt'] if n%2==0 else ['opt','base']
        got={}
        for name in order:
            got[name]=evaluate(x,POLICIES[name],STT[name])
        row=dict(it,t0=t0,**got); rows.append(row)
        print(f"{n+1}/{len(items)} {it['kind']} {it['voice']} s{it['speed']} g{it['gain']} "
              f"base_wake={got['base']['wake']} t_wake_rel={None if got['base']['t_wake'] is None else round(got['base']['t_wake']-t0)} "
              f"opt_wake={got['opt']['wake']} t_wake_rel={None if got['opt']['t_wake'] is None else round(got['opt']['t_wake']-t0)} "
              f"txt={got['base']['text']!r} snap={got['opt'].get('snap_text')!r}",flush=True)
    with open(f'{ROOT}/battery_results.json','w') as f: json.dump(rows,f,ensure_ascii=False,indent=1)
    for kind in ('pos','neg','fn'):
        sub=[r for r in rows if r['kind']==kind]
        for name in ('base','opt'):
            wakes=sum(1 for r in sub if r[name]['t_wake'] is not None)
            tw=[r[name]['t_wake']-r['t0'] for r in sub if r[name]['t_wake'] is not None]
            tf=[r[name]['t_final']-r['t0'] for r in sub if r[name]['t_final'] is not None]
            lat=[r[name]['early_lat'] for r in sub if r[name].get('early_lat')]
            splits=sum(1 for r in sub if r[name]['commits']>1)
            print(f"{kind} {name}: n={len(sub)} wake={wakes} t_wake med={statistics.median(tw):.0f} p95={pct(tw,0.95):.0f} "
                  f"t_final med={statistics.median(tf):.0f} p95={pct(tf,0.95):.0f} stt_lat med={statistics.median(lat):.0f} splits={splits}" if tw else
                  f"{kind} {name}: n={len(sub)} wake={wakes}")
    print('load_end',os.getloadavg())

if __name__=='__main__': main()
