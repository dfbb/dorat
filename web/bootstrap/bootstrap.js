(function(){
"use strict";
var CFG=__DORAT_CFG_JSON__;
var DOMAIN="dorat-fixed-url-v1";
var MQTT_TOPIC_PREFIX="dorat/fixed-url/";
var EXP_SKEW=300;
var TS_FUTURE_SKEW=900;
var FETCH_TIMEOUT_MS=8000;
var MQTT_TIMEOUT_MS=8000;
var MQTT_RETAIN_WAIT_MS=3000;
var AUTO_POLL_INTERVAL_MS=3000;
var state={origin:null,canonicalUrl:null,provider:null,sessionToken:null,theme:null,hydrated:false};
var cachedPassword=null;
var cachedKey=null;
var webCryptoMode=null;
var pollTimer=null;
var enc=new TextEncoder();
function clearPollTimer(){if(pollTimer!==null){clearTimeout(pollTimer);pollTimer=null;}}
var ui={
  root:document.getElementById("dorat-boot-root"),
  status:document.getElementById("dorat-boot-status"),
  form:document.getElementById("dorat-boot-form"),
  pw:document.getElementById("dorat-boot-pw"),
  submit:document.getElementById("dorat-boot-submit"),
  retry:document.getElementById("dorat-boot-retry"),
  open:document.getElementById("dorat-boot-open"),
  err:document.getElementById("dorat-boot-error"),
  meta:document.getElementById("dorat-boot-meta")
};
function setStatus(t){if(ui.status)ui.status.textContent=t;}
function setError(t){if(!ui.err)return;if(t){ui.err.textContent=t;ui.err.hidden=false;}else{ui.err.textContent="";ui.err.hidden=true;}}
function setMeta(t){if(!ui.meta)return;if(t){ui.meta.textContent=t;ui.meta.hidden=false;}else{ui.meta.textContent="";ui.meta.hidden=true;}}
function setOpenLink(url){if(!ui.open)return;if(url){ui.open.href=url;ui.open.hidden=false;}else{ui.open.hidden=true;if(typeof ui.open.removeAttribute==="function")ui.open.removeAttribute("href");else ui.open.href="";}}
function fetchWithTimeout(url,opts,ms){
  var timeoutMs=ms||FETCH_TIMEOUT_MS;
  if(typeof AbortController!=="function"){
    return fetch(url,opts);
  }
  var ctrl=new AbortController();
  var timer=setTimeout(function(){ctrl.abort();},timeoutMs);
  var merged={};
  if(opts){for(var k in opts){if(Object.prototype.hasOwnProperty.call(opts,k))merged[k]=opts[k];}}
  merged.signal=ctrl.signal;
  return fetch(url,merged).then(function(res){clearTimeout(timer);return res;},function(err){clearTimeout(timer);throw err;});
}
function applyTheme(theme){
  if(!theme||typeof theme!=="object")return;
  state.theme=theme;
  if(ui.root&&ui.root.style){
    var r=ui.root.style;
    if(typeof theme.background==="string")r.setProperty("--bg",theme.background);
    if(typeof theme.foreground==="string")r.setProperty("--fg",theme.foreground);
    if(Array.isArray(theme.palette)&&typeof theme.palette[4]==="string")r.setProperty("--accent",theme.palette[4]);
    if(Array.isArray(theme.palette)&&typeof theme.palette[1]==="string")r.setProperty("--danger",theme.palette[1]);
    if(theme.is_dark===false){
      r.setProperty("--surface","rgba(255,255,255,0.82)");
      r.setProperty("--border","rgba(0,0,0,0.16)");
      r.setProperty("--muted","rgba(0,0,0,0.62)");
      r.setProperty("--accent-fg","#ffffff");
    }else{
      r.setProperty("--surface","rgba(255,255,255,0.05)");
      r.setProperty("--border","rgba(255,255,255,0.14)");
      r.setProperty("--muted","rgba(255,255,255,0.62)");
      r.setProperty("--accent-fg","#0d1117");
    }
  }
  var m=document.querySelector('meta[name="theme-color"]');
  if(m&&typeof theme.background==="string")m.setAttribute("content",theme.background);
}
function b64uDecode(s){
  if(typeof s!=="string"||!/^[A-Za-z0-9_-]+$/.test(s))throw new Error("Invalid base64url");
  var pad=s.length%4;
  if(pad===1)throw new Error("Invalid base64url length");
  var b64=s.replace(/-/g,"+").replace(/_/g,"/")+(pad?"====".slice(pad):"");
  var bin=atob(b64);
  var out=new Uint8Array(bin.length);
  for(var i=0;i<bin.length;i++)out[i]=bin.charCodeAt(i);
  return out;
}
function isValidHost(h){
  if(!h||h.length>253)return false;
  var labels=h.split(".");
  for(var i=0;i<labels.length;i++){
    var lb=labels[i];
    if(!lb||lb.length>63||!/^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(lb))return false;
  }
  return true;
}
function normalizeTunnelUrl(raw){
  if(typeof raw!=="string"||!raw||/[\s\x00-\x1f\x7f]/.test(raw))return null;
  var u;
  try{u=new URL(raw);}catch(_e){return null;}
  if(u.protocol!=="https:"||u.username||u.password||u.search||u.hash)return null;
  if(u.pathname&&u.pathname!=="/")return null;
  if(u.port&&u.port!=="443")return null;
  var host=u.hostname.toLowerCase();
  if(!isValidHost(host))return null;
  var canonical="https://"+host+":443";
  if(raw!==canonical)return null;
  return{canonical:canonical,origin:"https://"+host};
}
function leToBig(bytes){
  var x=0n;
  for(var i=bytes.length-1;i>=0;i--)x=(x<<8n)|BigInt(bytes[i]);
  return x;
}
function mod(a,m){var r=a%m;return r>=0n?r:r+m;}
function modPow(b,e,m){
  var r=1n;b=mod(b,m);
  while(e>0n){if(e&1n)r=(r*b)%m;b=(b*b)%m;e>>=1n;}
  return r;
}
var ED_P=(1n<<255n)-19n;
var ED_L=(1n<<252n)+27742317777372353535851937790883648493n;
var ED_D=mod(-121665n*modPow(121666n,ED_P-2n,ED_P),ED_P);
var ED_D2=mod(2n*ED_D,ED_P);
var ED_SQRT_M1=modPow(2n,(ED_P-1n)/4n,ED_P);
function edAdd(P,Q){
  var A=mod((P[1]-P[0])*(Q[1]-Q[0]),ED_P);
  var B=mod((P[1]+P[0])*(Q[1]+Q[0]),ED_P);
  var C=mod(P[3]*ED_D2*Q[3],ED_P);
  var D=mod(2n*P[2]*Q[2],ED_P);
  var E=mod(B-A,ED_P),F=mod(D-C,ED_P),G=mod(D+C,ED_P),H=mod(B+A,ED_P);
  return[mod(E*F,ED_P),mod(G*H,ED_P),mod(F*G,ED_P),mod(E*H,ED_P)];
}
function edMul(s,P){
  var R=[0n,1n,1n,0n],Q=P;
  while(s>0n){if(s&1n)R=edAdd(R,Q);Q=edAdd(Q,Q);s>>=1n;}
  return R;
}
function edDecode(bytes){
  if(bytes.length!==32)return null;
  var copy=new Uint8Array(bytes);
  var sign=(copy[31]>>7)&1;
  copy[31]&=0x7f;
  var y=leToBig(copy);
  if(y>=ED_P)return null;
  var y2=mod(y*y,ED_P);
  var u=mod(y2-1n,ED_P);
  var v=mod(ED_D*y2+1n,ED_P);
  var v3=mod(v*v*v,ED_P);
  var v7=mod(v3*v3*v,ED_P);
  var x=mod(u*v3*modPow(u*v7,(ED_P-5n)/8n,ED_P),ED_P);
  var chk=mod(v*x*x,ED_P);
  if(chk!==u){
    if(chk!==mod(-u,ED_P))return null;
    x=mod(x*ED_SQRT_M1,ED_P);
  }
  if(x===0n&&sign===1)return null;
  if(Number(x&1n)!==sign)x=mod(-x,ED_P);
  return[x,y,1n,mod(x*y,ED_P)];
}
var ED_BX=15112221349535400772501151409588531511454012693041857206046113283949847762202n;
var ED_BY=46316835694926478169428394003475163141307993866256225615783033603165251855960n;
var ED_BASE=[ED_BX,ED_BY,1n,mod(ED_BX*ED_BY,ED_P)];
async function sha512(data){
  if(typeof crypto!=="undefined"&&crypto.subtle&&typeof crypto.subtle.digest==="function"){
    return new Uint8Array(await crypto.subtle.digest("SHA-512",data));
  }
  throw new Error("SHA-512 unavailable");
}
async function ed25519VerifyFallback(pkBytes,msgBytes,sigBytes){
  if(pkBytes.length!==32||sigBytes.length!==64)return false;
  var rBytes=sigBytes.slice(0,32);
  var s=leToBig(sigBytes.slice(32,64));
  if(s>=ED_L)return false;
  var A=edDecode(pkBytes);
  var R=edDecode(rBytes);
  if(!A||!R)return false;
  var combined=new Uint8Array(64+msgBytes.length);
  combined.set(rBytes,0);
  combined.set(pkBytes,32);
  combined.set(msgBytes,64);
  var h=await sha512(combined);
  var k=mod(leToBig(h),ED_L);
  var lhs=edMul(s,ED_BASE);
  var rhs=edAdd(R,edMul(k,A));
  return mod(lhs[0]*rhs[2],ED_P)===mod(rhs[0]*lhs[2],ED_P)&&mod(lhs[1]*rhs[2],ED_P)===mod(rhs[1]*lhs[2],ED_P);
}
async function verifyEd25519(pkBytes,msgBytes,sigBytes){
  if(webCryptoMode!==false&&typeof crypto!=="undefined"&&crypto.subtle){
    try{
      if(!cachedKey){
        cachedKey=await crypto.subtle.importKey("raw",pkBytes,{name:"Ed25519"},false,["verify"]);
      }
      var ok=await crypto.subtle.verify({name:"Ed25519"},cachedKey,sigBytes,msgBytes);
      webCryptoMode=true;
      return ok;
    }catch(_e){
      webCryptoMode=false;
    }
  }
  return ed25519VerifyFallback(pkBytes,msgBytes,sigBytes);
}
function decodeUtf8(bytes){
  if(typeof TextDecoder==="function")return new TextDecoder().decode(bytes);
  var out="";for(var i=0;i<bytes.length;i++)out+=String.fromCharCode(bytes[i]);
  return out;
}
function formatRejectDetail(msgCount,rejected){
  var parts=[];
  if(rejected.json)parts.push("json="+rejected.json);
  if(rejected.schema)parts.push("schema="+rejected.schema);
  if(rejected.time)parts.push("time="+rejected.time);
  if(rejected.url)parts.push("url="+rejected.url);
  if(rejected.sig)parts.push("sig="+rejected.sig);
  return "messages="+msgCount+(parts.length?", rejected: "+parts.join(", "):"");
}
async function verifyAnnouncementJson(rawJson,pkBytes,nowSec,best,rejected){
  var ann;
  try{ann=JSON.parse(rawJson);}catch(_e){rejected.json++;return{best:best,ok:false};}
  if(!ann||ann.v!==1||ann.topic!==CFG.topicId){rejected.schema++;return{best:best,ok:false};}
  if(typeof ann.provider!=="string"||!ann.provider||ann.provider.length>64||/[\s\x00-\x1f\x7f]/.test(ann.provider)){rejected.schema++;return{best:best,ok:false};}
  if(!Number.isSafeInteger(ann.ts)||!Number.isSafeInteger(ann.exp)||ann.ts<0||ann.exp<ann.ts){rejected.schema++;return{best:best,ok:false};}
  if(ann.exp<nowSec-EXP_SKEW||ann.ts>nowSec+TS_FUTURE_SKEW){rejected.time++;return{best:best,ok:false};}
  var norm=normalizeTunnelUrl(ann.url);
  if(!norm){rejected.url++;return{best:best,ok:false};}
  var sigBytes;
  try{sigBytes=b64uDecode(ann.sig);}catch(_e){rejected.sig++;return{best:best,ok:false};}
  if(sigBytes.length!==64){rejected.sig++;return{best:best,ok:false};}
  if(best&&(ann.ts<best.ts||(ann.ts===best.ts&&ann.exp<=best.exp)))return{best:best,ok:false};
  var canonicalMsg=DOMAIN+"\n"+ann.topic+"\n"+norm.canonical+"\n"+ann.provider+"\n"+ann.ts+"\n"+ann.exp;
  var valid=false;
  try{valid=await verifyEd25519(pkBytes,enc.encode(canonicalMsg),sigBytes);}catch(_e){valid=false;}
  if(valid){
    return{best:{origin:norm.origin,canonical:norm.canonical,provider:ann.provider,ts:ann.ts,exp:ann.exp},ok:true};
  }
  rejected.sig++;
  return{best:best,ok:false};
}
function mqttVarint(n){
  var out=[];
  do{var b=n&0x7f;n>>>=7;if(n>0)b|=0x80;out.push(b);}while(n>0);
  return out;
}
function mqttReadVarint(buf,off){
  var mul=1,val=0,i=off;
  for(var n=0;n<4;n++){
    if(i>=buf.length)return null;
    var b=buf[i++];
    val+=(b&0x7f)*mul;
    if((b&0x80)===0)return{val:val,next:i};
    mul*=128;
  }
  return{err:true};
}
function mqttStr(s){
  var b=enc.encode(s);
  var out=new Uint8Array(2+b.length);
  out[0]=(b.length>>8)&255;out[1]=b.length&255;out.set(b,2);
  return out;
}
function mqttConcat(parts){
  var total=0;
  for(var i=0;i<parts.length;i++)total+=parts[i].length;
  var out=new Uint8Array(total),off=0;
  for(var j=0;j<parts.length;j++){out.set(parts[j],off);off+=parts[j].length;}
  return out;
}
function mqttPacket(head,body){
  return mqttConcat([new Uint8Array([head]),new Uint8Array(mqttVarint(body.length)),body]);
}
function randomHex8(){
  if(typeof crypto!=="undefined"&&typeof crypto.getRandomValues==="function"){
    var b=new Uint8Array(4);crypto.getRandomValues(b);
    var s="";for(var i=0;i<4;i++)s+=(b[i]<16?"0":"")+b[i].toString(16);
    return s;
  }
  return Math.floor(Math.random()*0xffffffff).toString(16);
}
function discoverFromMqtt(pkBytes,nowSec){
  return new Promise(function(resolve,reject){
    var hostLabel=CFG.mqttWss;
    try{hostLabel=new URL(CFG.mqttWss).host||hostLabel;}catch(_e){}
    var ws=null,settled=false,subackDone=false,retainTimedOut=false,pendingVerify=0,msgCount=0;
    var best=null,rejected={json:0,schema:0,time:0,url:0,sig:0};
    var rxBuf=new Uint8Array(0);
    var retainTimer=null;
    var overallTimer=null;
    function cleanup(){
      if(overallTimer!==null){clearTimeout(overallTimer);overallTimer=null;}
      if(retainTimer!==null){clearTimeout(retainTimer);retainTimer=null;}
    }
    function closeWs(){
      if(!ws)return;
      try{if(ws.readyState===1)ws.send(new Uint8Array([0xe0,0x00]));}catch(_e){}
      try{ws.close(1000);}catch(_e){}
    }
    function finishOk(ep){
      if(settled)return;settled=true;cleanup();closeWs();resolve(ep);
    }
    function finishErr(err){
      if(settled)return;settled=true;cleanup();closeWs();reject(err);
    }
    function finishNoEp(){
      var err=new Error("No valid signed tunnel endpoint on MQTT ("+formatRejectDetail(msgCount,rejected)+").");
      err.code="NO_ENDPOINT";
      finishErr(err);
    }
    overallTimer=setTimeout(function(){
      if(best)finishOk(best);
      else if(subackDone&&pendingVerify===0)finishNoEp();
      else finishErr(new Error("MQTT discovery timed out ("+hostLabel+")"));
    },MQTT_TIMEOUT_MS);
    try{
      ws=new WebSocket(CFG.mqttWss,["mqtt"]);
      ws.binaryType="arraybuffer";
    }catch(err){
      finishErr(new Error("MQTT connect failed ("+hostLabel+"): "+(err&&err.message?err.message:String(err))));
      return;
    }
    function handleBytes(chunk){
      if(settled||!chunk||!chunk.length)return;
      rxBuf=mqttConcat([rxBuf,chunk]);
      while(rxBuf.length>=2&&!settled){
        var head=rxBuf[0];
        var pktType=head>>4;
        var flags=head&0x0f;
        var rv=mqttReadVarint(rxBuf,1);
        if(!rv)break;
        if(rv.err){finishErr(new Error("MQTT malformed packet ("+hostLabel+")"));return;}
        var end=rv.next+rv.val;
        if(rxBuf.length<end)break;
        var body=rxBuf.subarray(rv.next,end);
        rxBuf=rxBuf.subarray(end);
        if(pktType===2){
          if(body.length<2||body[1]!==0){
            finishErr(new Error("MQTT CONNACK rejected ("+hostLabel+", rc="+(body.length>=2?body[1]:-1)+")"));
            return;
          }
          var topicFilter=MQTT_TOPIC_PREFIX+CFG.topicId;
          var subBody=mqttConcat([new Uint8Array([0,1,0]),mqttStr(topicFilter),new Uint8Array([0])]);
          try{ws.send(mqttPacket(0x82,subBody));}catch(e){
            finishErr(new Error("MQTT subscribe failed ("+hostLabel+"): "+(e&&e.message?e.message:String(e))));
            return;
          }
        }else if(pktType===9){
          if(body.length<3){finishErr(new Error("MQTT malformed SUBACK ("+hostLabel+")"));return;}
          var sp=mqttReadVarint(body,2);
          if(!sp||sp.err||sp.next+sp.val>=body.length){finishErr(new Error("MQTT malformed SUBACK ("+hostLabel+")"));return;}
          var rc=body[sp.next+sp.val];
          if(rc>=0x80){finishErr(new Error("MQTT SUBSCRIBE rejected ("+hostLabel+", rc="+rc+")"));return;}
          subackDone=true;
          var reqBody=mqttConcat([mqttStr(MQTT_TOPIC_PREFIX+CFG.topicId+"/req"),new Uint8Array([0,0x3f])]);
          try{ws.send(mqttPacket(0x30,reqBody));}catch(_e){}
          if(retainTimer===null){
            retainTimer=setTimeout(function(){
              retainTimedOut=true;
              if(pendingVerify===0){
                if(best)finishOk(best);
                else finishNoEp();
              }
            },MQTT_RETAIN_WAIT_MS);
          }
        }else if(pktType===3){
          if(body.length<2)continue;
          var tlen=(body[0]<<8)|body[1];
          var pos=2+tlen;
          if(pos>body.length)continue;
          var qos=(flags>>1)&3;
          if(qos>0)pos+=2;
          if(pos>=body.length)continue;
          var pp=mqttReadVarint(body,pos);
          if(!pp||pp.err)continue;
          var payloadStart=pp.next+pp.val;
          if(payloadStart>body.length)continue;
          var payloadStr=decodeUtf8(body.subarray(payloadStart));
          if(!payloadStr)continue;
          msgCount++;
          pendingVerify++;
          (function(raw){
            verifyAnnouncementJson(raw,pkBytes,nowSec,best,rejected).then(function(res){
              pendingVerify--;
              if(settled)return;
              if(res.ok){
                best=res.best;
                finishOk(best);
              }else if(subackDone&&retainTimedOut&&pendingVerify===0){
                if(best)finishOk(best);
                else finishNoEp();
              }
            },function(){
              pendingVerify--;
              if(!settled&&subackDone&&retainTimedOut&&pendingVerify===0){
                if(best)finishOk(best);
                else finishNoEp();
              }
            });
          })(payloadStr);
        }else if(pktType===14){
          if(best)finishOk(best);
          else if(subackDone&&pendingVerify===0)finishNoEp();
          else finishErr(new Error("MQTT broker disconnected ("+hostLabel+")"));
          return;
        }
      }
    }
    ws.onopen=function(){
      if(settled)return;
      var cid="dorat-web-"+randomHex8();
      var connBody=mqttConcat([mqttStr("MQTT"),new Uint8Array([5,0x02,0,30,0]),mqttStr(cid)]);
      try{ws.send(mqttPacket(0x10,connBody));}catch(e){
        finishErr(new Error("MQTT CONNECT send failed ("+hostLabel+"): "+(e&&e.message?e.message:String(e))));
      }
    };
    ws.onmessage=function(ev){
      if(settled||!ev)return;
      var d=ev.data;
      if(d instanceof ArrayBuffer){handleBytes(new Uint8Array(d));}
      else if(ArrayBuffer.isView(d)){handleBytes(new Uint8Array(d.buffer,d.byteOffset,d.byteLength));}
      else if(d&&typeof d.arrayBuffer==="function"){
        d.arrayBuffer().then(function(ab){handleBytes(new Uint8Array(ab));},function(){});
      }
    };
    ws.onerror=function(){
      if(best)finishOk(best);
      else finishErr(new Error("MQTT WebSocket error ("+hostLabel+")"));
    };
    ws.onclose=function(ev){
      if(settled)return;
      if(best)finishOk(best);
      else if(subackDone&&pendingVerify===0)finishNoEp();
      else finishErr(new Error("MQTT connection closed ("+hostLabel+", code="+(ev?ev.code:0)+")"));
    };
  });
}
async function discoverFromNtfy(pkBytes,nowSec){
  var pollUrl=CFG.ntfyBase.replace(/\/+$/,"")+"/"+encodeURIComponent(CFG.topicId)+"/json?poll=1&since=12h";
  var res;
  try{
    res=await fetchWithTimeout(pollUrl,{cache:"no-store",mode:"cors"});
  }catch(fetchErr){
    var hostLabel=CFG.ntfyBase;
    try{hostLabel=new URL(CFG.ntfyBase).host||hostLabel;}catch(_e){}
    var msg=fetchErr&&fetchErr.message?fetchErr.message:String(fetchErr);
    throw new Error("Discovery fetch failed ("+hostLabel+"): "+msg);
  }
  if(!res.ok)throw new Error("ntfy poll failed (HTTP "+res.status+")");
  var text=await res.text();
  var lines=text.split(/\r?\n/);
  var best=null;
  var msgCount=0;
  var rejected={json:0,schema:0,time:0,url:0,sig:0};
  for(var i=0;i<lines.length;i++){
    var ln=lines[i].trim();
    if(!ln)continue;
    var evt;
    try{evt=JSON.parse(ln);}catch(_e){continue;}
    if(!evt||evt.event!=="message"||typeof evt.message!=="string")continue;
    msgCount++;
    var check=await verifyAnnouncementJson(evt.message,pkBytes,nowSec,best,rejected);
    best=check.best;
  }
  if(!best){
    var noEpErr=new Error("No valid signed tunnel endpoint found ("+formatRejectDetail(msgCount,rejected)+"). Ensure Dorat Remote Access is running.");
    noEpErr.code="NO_ENDPOINT";
    throw noEpErr;
  }
  return best;
}
async function discoverEndpoint(){
  var pkBytes;
  try{pkBytes=b64uDecode(CFG.publicKeyB64);}catch(_e){
    var badPkErr=new Error("Invalid embedded public key");
    badPkErr.code="FATAL_CONFIG";
    throw badPkErr;
  }
  if(pkBytes.length!==32){
    var badLenErr=new Error("Invalid embedded public key");
    badLenErr.code="FATAL_CONFIG";
    throw badLenErr;
  }
  var nowSec=Math.floor(Date.now()/1000);
  var ntfyErr=null;
  try{
    return await discoverFromNtfy(pkBytes,nowSec);
  }catch(err){
    ntfyErr=err;
  }
  if(CFG.mqttWss&&typeof WebSocket==="function"){
    try{
      return await discoverFromMqtt(pkBytes,nowSec);
    }catch(mqttErr){
      if(ntfyErr&&ntfyErr.code==="NO_ENDPOINT"&&mqttErr&&mqttErr.code==="NO_ENDPOINT"){
        throw ntfyErr;
      }
      var m1=ntfyErr&&ntfyErr.message?ntfyErr.message:String(ntfyErr);
      var m2=mqttErr&&mqttErr.message?mqttErr.message:String(mqttErr);
      throw new Error(m1+"; MQTT backup failed: "+m2);
    }
  }
  throw ntfyErr;
}
async function fetchStatus(origin){
  var res;
  try{
    res=await fetchWithTimeout(origin+"/_remote/status",{cache:"no-store",mode:"cors"});
  }catch(fetchErr){
    var msg=fetchErr&&fetchErr.message?fetchErr.message:String(fetchErr);
    var hint=/\.tunnl\.gg$/i.test(origin)?" (tunnl.gg browser warning blocks cross-origin requests; open the tunnel directly or upgrade Dorat host)":"";
    var e=new Error("Tunnel host unreachable ("+origin+"): "+msg+hint);
    e.code="TUNNEL_UNREACHABLE";
    e.tunnelOrigin=origin;
    throw e;
  }
  if(!res.ok)throw new Error("Host status failed (HTTP "+res.status+")");
  var data=await res.json();
  if(data&&data.theme)applyTheme(data.theme);
  return data;
}
async function login(origin,password){
  var res=await fetchWithTimeout(origin+"/_remote/login",{
    method:"POST",
    mode:"cors",
    credentials:"omit",
    headers:{"Content-Type":"application/json","X-Dorat-Bootstrap":"1"},
    body:JSON.stringify({password:password})
  });
  if(res.status===401){
    cachedPassword=null;
    state.sessionToken=null;
    var e=new Error("Invalid remote password.");
    e.code="AUTH_INVALID";
    e.status=401;
    e.authError=true;
    throw e;
  }
  if(res.status===429){
    var retryAfter=res.headers.get("Retry-After")||"60";
    throw new Error("Too many attempts. Try again in "+retryAfter+"s.");
  }
  if(!res.ok)throw new Error("Login failed (HTTP "+res.status+")");
  var data=await res.json();
  if(!data||!data.ok||typeof data.session_token!=="string"||!data.session_token){
    throw new Error("Server returned an invalid session response.");
  }
  cachedPassword=password;
  state.sessionToken=data.session_token;
  return state.sessionToken;
}
function buildWsUrl(origin){
  var wsOrigin=origin.replace(/^https:/i,"wss:");
  return wsOrigin+"/ws";
}
function probeWss(origin,token){
  return new Promise(function(resolve,reject){
    var done=false;
    var ws;
    var timer=setTimeout(function(){
      if(done)return;done=true;
      try{if(ws)ws.close();}catch(_e){}
      reject(new Error("WebSocket probe timed out."));
    },5000);
    try{
      ws=new WebSocket(buildWsUrl(origin),["dorat.v1","dorat.token."+token]);
    }catch(err){
      clearTimeout(timer);done=true;reject(err);return;
    }
    ws.onopen=function(){
      if(done)return;done=true;clearTimeout(timer);
      try{ws.close(1000,"probe");}catch(_e){}
      resolve();
    };
    ws.onerror=function(){
      if(done)return;done=true;clearTimeout(timer);
      reject(new Error("WebSocket connection failed."));
    };
    ws.onclose=function(ev){
      if(done)return;done=true;clearTimeout(timer);
      if(ev&&ev.code===1000)resolve();
      else reject(new Error("WebSocket closed before open ("+(ev?ev.code:0)+")."));
    };
  });
}
function absUrl(raw,origin){
  try{return new URL(raw,origin+"/").href;}catch(_e){return raw;}
}
async function hydrateApp(origin){
  var res=await fetch(origin+"/index.html",{cache:"no-store",mode:"cors"});
  if(!res.ok)throw new Error("Failed to load Dorat web app (HTTP "+res.status+")");
  var html=await res.text();
  var doc=new DOMParser().parseFromString(html,"text/html");
  var docTheme=doc.documentElement&&doc.documentElement.getAttribute?doc.documentElement.getAttribute("data-theme"):null;
  if(!docTheme)docTheme=(state.theme&&state.theme.is_dark===false)?"light":"dark";
  if(document.documentElement&&document.documentElement.setAttribute){
    document.documentElement.setAttribute("data-theme",docTheme);
  }
  var stylePromises=[];
  var headNodes=Array.prototype.slice.call(doc.head.children);
  for(var i=0;i<headNodes.length;i++){
    var node=headNodes[i];
    var tag=node.tagName.toLowerCase();
    if(tag==="base")continue;
    if(tag==="title"){document.title=node.textContent||"dorat";continue;}
    if(tag==="link"){
      var link=document.createElement("link");
      for(var a=0;a<node.attributes.length;a++){
        var at=node.attributes[a];
        if(at.name==="href")link.setAttribute("href",absUrl(at.value,origin));
        else link.setAttribute(at.name,at.value);
      }
      if((link.getAttribute("rel")||"").toLowerCase()==="stylesheet"){
        link.crossOrigin="anonymous";
        stylePromises.push(new Promise(function(r){link.onload=r;link.onerror=r;}));
      }
      document.head.appendChild(link);
      continue;
    }
    if(tag==="meta"){
      var metaId=node.getAttribute("id");
      var name=node.getAttribute("name");
      var existing=null;
      if(metaId)existing=document.getElementById(metaId);
      if(!existing&&name)existing=document.head.querySelector('meta[name="'+name+'"]');
      if(existing){
        if(metaId)existing.setAttribute("id",metaId);
        existing.setAttribute("content",node.getAttribute("content")||"");
        continue;
      }
      document.head.appendChild(document.importNode(node,true));
      continue;
    }
    if(tag==="style"){
      document.head.appendChild(document.importNode(node,true));
    }
  }
  if(stylePromises.length){
    await Promise.race([Promise.all(stylePromises),new Promise(function(r){setTimeout(r,2500);})]);
  }
  var liveBootStyle=document.getElementById("__livecodes_styles__");
  if(liveBootStyle)liveBootStyle.remove();
  var standaloneBootStyle=document.getElementById("__dorat_boot_style__");
  if(standaloneBootStyle)standaloneBootStyle.remove();
  var bodyClone=doc.body.cloneNode(true);
  var scripts=Array.prototype.slice.call(bodyClone.querySelectorAll("script"));
  for(var s=0;s<scripts.length;s++)scripts[s].remove();
  var relEls=bodyClone.querySelectorAll("[src],[href],[xlink\\:href]");
  for(var rIdx=0;rIdx<relEls.length;rIdx++){
    var el=relEls[rIdx];
    ["src","href","xlink:href"].forEach(function(attr){
      var v=el.getAttribute(attr);
      if(v&&!/^(https?:|data:|blob:|#|mailto:)/i.test(v)){
        el.setAttribute(attr,absUrl(v,origin));
      }
    });
  }
  document.body.className=doc.body.className||"";
  document.body.innerHTML=bodyClone.innerHTML;
  state.hydrated=true;
  for(var j=0;j<scripts.length;j++){
    var old=scripts[j];
    var sc=document.createElement("script");
    for(var k=0;k<old.attributes.length;k++){
      var attr=old.attributes[k];
      if(attr.name==="src")sc.setAttribute("src",absUrl(attr.value,origin));
      else sc.setAttribute(attr.name,attr.value);
    }
    if(old.getAttribute("src")&&!sc.crossOrigin)sc.crossOrigin="anonymous";
    if(!old.getAttribute("src"))sc.textContent=old.textContent||"";
    sc.async=false;
    document.body.appendChild(sc);
  }
}
async function resolveEndpoint(opts){
  var force=!!(opts&&opts.forceRefresh);
  var isReconnect=!!(opts&&opts.isReconnect);
  var pw=(opts&&typeof opts.password==="string")?opts.password:cachedPassword;
  var prevOrigin=state.origin;
  var discovered=false;
  if(force||isReconnect||!state.origin){
    try{
      var ep=await discoverEndpoint();
      discovered=true;
      state.origin=ep.origin;
      state.canonicalUrl=ep.canonical;
      state.provider=ep.provider;
      if(ep.origin!==prevOrigin)state.sessionToken=null;
    }catch(discErr){
      if(force||!state.origin)throw discErr;
    }
  }
  try{
    await fetchStatus(state.origin);
  }catch(statusErr){
    if(!force&&!discovered){
      var retryEp=await discoverEndpoint();
      state.origin=retryEp.origin;
      state.canonicalUrl=retryEp.canonical;
      state.provider=retryEp.provider;
      if(retryEp.origin!==prevOrigin)state.sessionToken=null;
      await fetchStatus(state.origin);
    }else{
      throw statusErr;
    }
  }
  if(!state.sessionToken){
    if(!pw){
      var authErr=new Error("Password required.");
      authErr.status=401;
      authErr.authError=true;
      throw authErr;
    }
    await login(state.origin,pw);
  }
  return{
    apiBase:state.origin,
    wsUrl:buildWsUrl(state.origin),
    sessionToken:state.sessionToken,
    theme:state.theme
  };
}
var bootstrap={
  getSessionToken:function(){return state.sessionToken;},
  setSessionToken:function(t){state.sessionToken=(typeof t==="string"&&t)?t:null;},
  setPassword:function(pw){cachedPassword=(typeof pw==="string"&&pw)?pw:null;},
  getTheme:function(){return state.theme;},
  clearCredentials:function(){cachedPassword=null;state.sessionToken=null;},
  resolveEndpoint:resolveEndpoint
};
Object.defineProperty(bootstrap,"apiBase",{get:function(){return state.origin;},enumerable:true});
Object.defineProperty(bootstrap,"sessionToken",{get:function(){return state.sessionToken;},enumerable:true});
window.__DORAT_BOOTSTRAP__=bootstrap;
async function initDiscovery(opts){
  var background=!!(opts&&opts.background);
  clearPollTimer();
  if(state.hydrated)return;
  if(!background){
    setError("");
    setOpenLink("");
    ui.retry.hidden=true;
    ui.form.hidden=true;
    setStatus("Discovering host endpoint...");
  }
  try{
    var ep=await discoverEndpoint();
    if(state.hydrated)return;
    state.origin=ep.origin;
    state.canonicalUrl=ep.canonical;
    state.provider=ep.provider;
    setMeta(ep.provider+" · "+ep.origin);
    setStatus("Checking host status...");
    await fetchStatus(ep.origin);
    setError("");
    setOpenLink("");
    ui.retry.hidden=true;
    setStatus("Enter your remote password to connect.");
    ui.form.hidden=false;
    ui.pw.focus();
  }catch(err){
    if(state.hydrated)return;
    state.origin=null;
    state.canonicalUrl=null;
    state.provider=null;
    ui.retry.hidden=false;
    setOpenLink(err&&err.code==="TUNNEL_UNREACHABLE"&&err.tunnelOrigin?err.tunnelOrigin:"");
    setError(err&&err.message?err.message:String(err));
    if(err&&err.code==="FATAL_CONFIG"){
      setStatus("Could not reach Dorat host.");
    }else if(err&&err.code==="NO_ENDPOINT"){
      setStatus("Waiting for Dorat host to publish tunnel endpoint...");
      pollTimer=setTimeout(function(){pollTimer=null;initDiscovery({background:true});},AUTO_POLL_INTERVAL_MS);
    }else{
      setStatus("Waiting for Dorat host to become reachable...");
      pollTimer=setTimeout(function(){pollTimer=null;initDiscovery({background:true});},AUTO_POLL_INTERVAL_MS);
    }
  }
}
if(ui.retry)ui.retry.addEventListener("click",function(){initDiscovery();});
if(ui.form)ui.form.addEventListener("submit",async function(ev){
  ev.preventDefault();
  clearPollTimer();
  var pw=ui.pw.value;
  if(!pw)return;
  ui.submit.disabled=true;
  setError("");
  setStatus("Signing in...");
  try{
    if(!state.origin){
      var ep=await discoverEndpoint();
      state.origin=ep.origin;
      state.canonicalUrl=ep.canonical;
      state.provider=ep.provider;
      await fetchStatus(ep.origin);
    }
    var tok=await login(state.origin,pw);
    setStatus("Verifying WebSocket...");
    await probeWss(state.origin,tok);
    setStatus("Launching terminal...");
    await hydrateApp(state.origin);
  }catch(err){
    ui.submit.disabled=false;
    if(err&&err.code==="AUTH_INVALID"){
      ui.pw.value="";
      ui.pw.focus();
      setStatus("Enter your remote password to connect.");
    }else{
      setStatus("Connection failed.");
      ui.retry.hidden=false;
    }
    setError(err&&err.message?err.message:String(err));
  }
});
initDiscovery();
})();