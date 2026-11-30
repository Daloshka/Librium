let mobileState=null;
let mobileChanging=false;
let mobileStatusRequest=0;
async function refreshMobile(){
  if(!window.librium?.mobileStatus){$('mobile-state').textContent=t('phone.electronOnly');$('mobile-toggle').disabled=true;return;}
  if(mobileChanging)return;
  const request=++mobileStatusRequest;
  try{
    const state=await window.librium.mobileStatus();
    if(request===mobileStatusRequest){mobileState=state;renderMobile();}
  }catch(error){if(request===mobileStatusRequest)$('mobile-state').textContent=error.message;}
}
function renderPhoneShortcut(){
  const address=mobileState.address||$('mobile-address').value;
  $('phone-shortcut-address').textContent=address?`${address}:${mobileState.proxyPort}`:'';
}
function renderMobile(){
  const select=$('mobile-address'),previous=select.value;select.replaceChildren();
  for(const adapter of mobileState.addresses){const option=el('option',`${adapter.address}:${mobileState.proxyPort} · ${adapter.name}`);option.value=adapter.address;select.append(option);}
  if(mobileState.address)select.value=mobileState.address;else if([...select.options].some(o=>o.value===previous))select.value=previous;
  renderPhoneShortcut();
  select.disabled=mobileState.enabled;
  $('mobile-toggle').disabled=!mobileState.enabled&&!mobileState.addresses.length;
  $('mobile-toggle').textContent=t(mobileState.enabled?'phone.disable':'phone.enable');
  $('mobile-state').textContent=mobileState.enabled?t('phone.enabled',{address:mobileState.address,port:mobileState.proxyPort}):t(mobileState.addresses.length?'phone.pickAddress':'phone.noAddress');
  $('mobile-details').hidden=!mobileState.enabled;
  mobileFirewallHint(mobileState.proxyPort,mobileState.certificatePort);
  if(mobileState.enabled){$('mobile-host').textContent=mobileState.address;$('mobile-port').textContent=mobileState.proxyPort;$('mobile-url').value=mobileState.url;if($('mobile-qr').dataset.url!==mobileState.url){$('mobile-qr').innerHTML=qr.svg(mobileState.url,2);$('mobile-qr').dataset.url=mobileState.url;}$('mobile-client').textContent=mobileState.lastClient?t('phone.lastClient',{client:mobileState.lastClient}):t('phone.noClient');}
}
function mobileFirewallHint(proxyPort=Number(proxyAddress.split(':')[1])||8080,certificatePort=proxyPort+1){
  const windows=platform==='win32';
  $('mobile-firewall').hidden=!windows;$('mobile-firewall-hint').hidden=!windows;
  if(windows)$('mobile-firewall-hint').textContent=t('phone.firewallWindows',{proxyPort,certificatePort});
}
mobileFirewallHint();
function openPhoneSetup(){
  showSetupTab('phone');
  return refreshMobile();
}
$('phone').onclick=openPhoneSetup;
$('phone-shortcut').onclick=openPhoneSetup;
$('mobile-address').onchange=renderPhoneShortcut;
if(window.librium?.mobileStatus){
  $('phone-shortcut').hidden=false;
  refreshMobile();
  window.addEventListener('focus',refreshMobile);
}
$('mobile-refresh').onclick=refreshMobile;
$('mobile-toggle').onclick=async()=>{
  mobileChanging=true;
  mobileStatusRequest++;
  $('mobile-toggle').disabled=true;
  $('mobile-address').disabled=true;
  try{mobileState=mobileState.enabled?await window.librium.mobileDisable():await window.librium.mobileEnable($('mobile-address').value);renderMobile();}
  catch(error){$('mobile-state').textContent=error.message;$('mobile-toggle').disabled=false;$('mobile-address').disabled=mobileState.enabled;}
  finally{mobileChanging=false;}
};
$('mobile-copy').onclick=async()=>{try{await window.librium.copy(mobileState.url);toast(t('phone.linkCopied'));}catch(error){$('mobile-state').textContent=error.message;}};
$('mobile-firewall').onclick=async()=>{
  if(!mobileState?.enabled)return;
  const command=`New-NetFirewallRule -DisplayName 'Librium Phone LAN' -Direction Inbound -Action Allow -Protocol TCP -LocalAddress ${mobileState.address} -LocalPort ${mobileState.proxyPort},${mobileState.certificatePort} -RemoteAddress LocalSubnet -Profile Private`;
  try{await window.librium.copy(command);$('mobile-state').textContent=t('phone.commandCopied');}catch(error){$('mobile-state').textContent=error.message;}
};
