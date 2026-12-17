// Chatcord desktop client: the web app in its own window. No Chrome "sharing" bar, and our own screen/window picker.
const{app,BrowserWindow,session,desktopCapturer,ipcMain,shell}=require("electron");
const URL_=process.env.CHATCORD_URL||"https://chat.jordypostelmans.com",ORIGIN=new URL(URL_).origin; // ponytail: URL is hardcoded; env var overrides it
let win;
function pick(){ // shows a source picker, resolves to the chosen desktopCapturer source or null
  return new Promise(async res=>{
    const src=await desktopCapturer.getSources({types:["screen","window"],thumbnailSize:{width:320,height:180}});
    const p=new BrowserWindow({parent:win,modal:true,width:760,height:560,title:"Share your screen",autoHideMenuBar:true,backgroundColor:"#111113",webPreferences:{nodeIntegration:true,contextIsolation:false}});
    let done=false;const fin=v=>{if(done)return;done=true;ipcMain.removeAllListeners("picked");res(v);p.isDestroyed()||p.close()};
    ipcMain.once("picked",(_,id)=>fin(src.find(s=>s.id==id)||null));p.on("closed",()=>fin(null));
    await p.loadFile("picker.html");p.webContents.send("sources",src.map(s=>({id:s.id,name:s.name,img:s.thumbnail.toDataURL(),screen:s.id.startsWith("screen")})));
  })}
app.whenReady().then(()=>{
  const ses=session.defaultSession;
  ses.setPermissionRequestHandler((wc,perm,cb)=>cb(["media","display-capture","clipboard-sanitized-write","notifications","fullscreen"].includes(perm)&&new URL(wc.getURL()).origin==ORIGIN));
  ses.setDisplayMediaRequestHandler(async(req,cb)=>{const s=await pick();s?cb({video:s,...(s.id.startsWith("screen")?{audio:"loopback"}:{})}):cb({})});
  win=new BrowserWindow({width:1280,height:800,backgroundColor:"#0a0a0b",title:"Chatcord",autoHideMenuBar:true});
  win.loadURL(URL_);
  win.webContents.setWindowOpenHandler(({url})=>{shell.openExternal(url);return{action:"deny"}}); // links open in your normal browser
});
app.on("window-all-closed",()=>app.quit());
