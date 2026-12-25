const $=id=>document.getElementById(id),call=(c,a)=>window.__TAURI__.core.invoke(c,a);
try{$("addr").value=localStorage.peer||"";$("side").value=localStorage.side||"right"}catch(e){}
const TEXT={
 listening:["연결을 기다리는 중",s=>`내 주소: ${s.addresses.join(", ")||"네트워크를 확인하세요"}`],
 asking:["연결 요청",s=>`${s.peer}에서 이 컴퓨터의 마우스·키보드를 조작하려고 합니다. 직접 요청한 것일 때만 허용하세요.`],
 receiving:["조작받는 중",s=>`${s.peer}에서 ${s.away?"지금 조작하고 있습니다":"연결되어 있습니다"}.`],
 connecting:["연결하는 중",s=>s.peer],
 waiting:["허용을 기다리는 중",()=>"상대 컴퓨터에서 '허용'을 눌러 주세요."],
 controlling:["연결됨",s=>s.away?"지금 상대 컴퓨터를 조작하고 있습니다.":"마우스를 화면 끝으로 밀면 상대 컴퓨터로 넘어갑니다."]};
let last="";
function show(s){const t=TEXT[s.state];$("recv").hidden=$("ctrl").hidden=!!t;$("now").hidden=!t;
 $("allow").hidden=s.state!=="asking";$("code").textContent=s.state==="listening"?s.code:"";
 if(t){$("title").textContent=t[0];$("info").textContent=t[1](s);$("msg").textContent=""}else if(last!=="idle")$("msg").textContent=s.message;last=s.state}
const refresh=()=>call("share_status").then(show).catch(()=>{});
async function run(c,a){$("msg").textContent="";try{await call(c,a)}catch(e){$("msg").textContent=String(e)}refresh()}
$("listen").onclick=()=>run("share_listen");
$("connect").onclick=()=>{const address=$("addr").value.trim(),right=$("side").value==="right";try{localStorage.peer=address;localStorage.side=$("side").value}catch(e){}run("share_connect",{address,code:$("pin").value,right});$("pin").value=""};
$("allow").onclick=()=>run("share_allow",{allow:true});$("stop").onclick=()=>run("share_stop");
setInterval(refresh,500);refresh();
