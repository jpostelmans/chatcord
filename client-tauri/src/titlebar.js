// Replaces the Windows title bar with a slim black one (arrows, centred title, window buttons), injected into the site on every load
(()=>{
  if(window.top!==window)return;
  const css=`#tb{position:fixed;top:0;left:0;right:0;height:32px;background:#000;z-index:2147483647;display:flex;align-items:center;color:#b5b6ba;font:13px system-ui,"Segoe UI",sans-serif;user-select:none;-webkit-user-select:none}
#tb *{pointer-events:auto}#tb .sp{flex:1;height:100%;display:flex;align-items:center;justify-content:center;min-width:0}#tb .ti{display:flex;align-items:center;gap:8px;white-space:nowrap;overflow:hidden;color:#dbdee1;pointer-events:none}#tb .ti span{overflow:hidden;text-overflow:ellipsis}#tb .ti i{flex:none;display:grid;place-items:center;width:18px;height:18px;border-radius:50%;font:700 10px system-ui,sans-serif;font-style:normal;color:#fff}#tb .ti svg{flex:none;width:16px;height:16px;fill:currentColor;stroke:none}
#tb .nv{display:flex;padding-left:0;width:140px}#tb .b{width:46px;height:32px;display:grid;place-items:center;cursor:default;color:#b5b6ba}#tb .b:hover{background:#2b2d31;color:#fff}#tb .b.x:hover{background:#e81123}#tb .b.up{color:#23a55a;display:none}#tb .b.up:hover{color:#2dc770}#tb .b.up svg{width:16px;height:16px;stroke-width:2}
#tb .nv .b{width:36px;border-radius:4px}#tb svg{width:14px;height:14px;fill:none;stroke:currentColor;stroke-width:1.4}
#sres{top:81px!important}body{margin-top:32px!important;height:calc(100vh - 32px)!important}`;
  const ic={back:'<path d="M9 2L4 7l5 5M4 7h8"/>',fwd:'<path d="M5 2l5 5-5 5M10 7H2"/>',min:'<path d="M2 7h10"/>',max:'<rect x="2.5" y="2.5" width="9" height="9"/>',x:'<path d="M2 2l10 10M12 2L2 12"/>',upd:'<path d="M7 12V2M2.5 6.5L7 2l4.5 4.5"/>'};
  const b=(k,c="")=>`<div class="b ${c}" data-w="${k}"><svg viewBox="0 0 14 14">${ic[k]}</svg></div>`;
  const go=()=>{
    if(document.getElementById("tb"))return;
    const s=document.createElement("style");s.textContent=css;document.documentElement.appendChild(s);
    const t=document.createElement("div");t.id="tb";t.setAttribute("data-tauri-drag-region","");
    t.innerHTML=`<div class="nv">${b("back")}${b("fwd")}</div><div class="sp" data-tauri-drag-region><span class="ti"></span></div><div style="display:flex;width:140px;justify-content:flex-end">${b("upd","up")}${b("min")}${b("max")}${b("x","x")}</div>`;
    document.documentElement.appendChild(t);const up=t.querySelector(".up");up.title="Update ready: click to restart";if(window.__ccu)up.style.display="grid";
    const ti=t.querySelector(".ti"),upd=()=>{if(!window.__tt)return void(ti.textContent=document.title||"Chatcord");const [x,i]=window.__tt;ti.replaceChildren();ti.insertAdjacentHTML("beforeend",i);const sp=document.createElement("span");sp.textContent=x;ti.append(sp)};upd();window.__tbupd=upd;
    new MutationObserver(upd).observe(document.querySelector("title")||document.head,{childList:true,subtree:true,characterData:true});
    const w=window.__TAURI__.window.getCurrentWindow();
    t.onclick=e=>{const k=e.target.closest("[data-w]")?.dataset.w;if(!k)return;
      ({back:()=>window.__nav?__nav.back():history.back(),fwd:()=>window.__nav?__nav.fwd():history.forward(),min:()=>w.minimize(),max:()=>w.toggleMaximize(),x:()=>w.close(),upd:()=>window.__TAURI__.core.invoke("update_restart")})[k]()};
  };
  window.ccTitle=(t,i)=>{window.__tt=[t,i];window.__tbupd&&__tbupd()}; // the page tells us where you are (name + small picture); older pages just set document.title
  window.ccUpdate=()=>{window.__ccu=1;const e=document.querySelector("#tb .up");if(e)e.style.display="grid";
    // restart by itself once you're not looking at the window and not in a call (the arrow stays for when you are)
    if(!document.hasFocus()&&typeof vc!="undefined"&&!vc)window.__TAURI__.core.invoke("update_restart")}; // the app calls this once a newer version is installed and waiting for a restart
  document.readyState=="loading"?document.addEventListener("DOMContentLoaded",go):go();
})();
