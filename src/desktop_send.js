// Sends one plain-text chat message, with URLs as links, through the Teams window's own
// GraphQL client, exactly as its Send button does; Teams performs the request with its own
// sign-in. Evaluated as `(script)(params, select)`, with JSON params and the fixed cache
// selector. Returns only ids, timestamps and Teams' status label, never message contents.
// `{probe: true}` only reports whether this page hosts the client and sends nothing.
async(p,select)=>{const fiber=e=>{const k=e&&Object.keys(e).find(k=>k.startsWith('__reactFiber$'));return k&&e[k]},
core=globalThis.__teamsCliCore?.ready===true?globalThis.__teamsCliCore:null,
client=core?.client||(()=>{for(const s of['[contenteditable="true"]','#app [data-tid]','#app *']){let n=0;
for(let f=fiber(document.querySelector(s));f&&n<5000;f=f.return,n++){const v=f.type&&f.type._context&&f.memoizedProps&&f.memoizedProps.value;
if(v&&v.defaultClient&&typeof v.defaultClient.mutate=='function')return v.defaultClient}}})();
if(p.probe)return{main:!!client};if(!client)return{error:'layout'};
const req=q=>new Promise((r,j)=>{q.onsuccess=()=>r(q.result);q.onerror=()=>j(q.error)}),
cache=select(await indexedDB.databases());if(cache.error)return{error:cache.error};
const db=await req(indexedDB.open(cache.conversation));try{if(!await req(db.transaction('conversations').objectStore('conversations').get(p.chat)))return{error:'not_found'}}finally{db.close()}
const replyTo=typeof p.replyTo==='string'?p.replyTo:null,
target=replyTo?await(async()=>{let found=null;const names=[cache.replies,...(cache.older||[])].filter(Boolean).slice(0,5);
const plain=v=>String(v||'').slice(0,16384).replace(/<(?:br|\/p|\/div|\/li)\b[^>]*>/gi,' ').replace(/<[^>]*>/g,' ').replace(/&(#x[0-9a-f]+|#\d+|amp|lt|gt|quot|apos|nbsp);/gi,(m,e)=>({amp:'&',lt:'<',gt:'>',quot:'"',apos:"'",nbsp:' '}[e.toLowerCase()]||' ')).split(/\s+/).join(' ').trim();
for(const name of names){let db;try{db=await req(indexedDB.open(name));const stores=[...db.objectStoreNames].filter(n=>/^replychains(-\d+)?$/.test(n)).sort((a,b)=>+(a.split('-')[1]||1)-+(b.split('-')[1]||1)).slice(0,8);
for(const store of stores){const rows=await req(db.transaction(store).objectStore(store).getAll(IDBKeyRange.bound([p.chat],[p.chat,[]])));
for(const rc of rows)for(const m of Object.values(rc&&rc.messageMap||{})){if(!m||m.id!==replyTo)continue;
const candidate={id:m.id,creator:m.creator,time:Math.trunc(+m.originalArrivalTime),name:typeof m.imDisplayName==='string'&&m.imDisplayName.trim()?m.imDisplayName.trim():'Unknown sender',preview:plain(m.content)||'[attachment or no text]',sharedRefId:typeof m.sharedRefId==='string'?m.sharedRefId:null,replyChainId:typeof m.replyChainId==='string'?m.replyChainId:null,deleted:!!m.deletionInfo||!!m.deleteTime,system:/^(ThreadActivity|Event|Control)\//.test(m.messageType||'')};
const signature=JSON.stringify(candidate);if(found&&found.signature!==signature)return{error:'target_ambiguous'};found={signature,candidate}}}}catch(e){return{error:'target_unavailable'}}finally{if(db)db.close()}}
if(!found)return{error:'target_not_found'};const m=found.candidate;
if(m.deleted||m.system||typeof m.creator!=='string'||!m.creator||!Number.isSafeInteger(m.time)||m.time<=0)return{error:'target_not_found'};return m})():null,
quoteTarget=replyTo&&target&&!target.error?target:null;
if(replyTo&&!quoteTarget)return target;
const N=v=>({kind:'Name',value:v}),V=v=>({kind:'Variable',name:N(v)}),T=(t,r)=>r?{kind:'NonNullType',type:{kind:'NamedType',name:N(t)}}:{kind:'NamedType',name:N(t)},
vars=[['convId','ID',1],['message','SendMessageInput',1],['action','SendMessageAction',1],['originalConvId','ID'],['correlationId','ID'],
['offlineActionOptions','OfflineActionOptions'],['includeRepliesSummary','Boolean',0,{kind:'BooleanValue',value:false}]],
field=v=>({kind:'Field',name:N(v)}),
coreVar=['withChatNetworkFallback','Boolean'],
sendVars=core?vars.slice(0,6).concat([coreVar]):vars.slice(0,6),
allVars=core?vars.concat([coreVar]):vars,
mutation={kind:'Document',definitions:[{kind:'OperationDefinition',operation:'mutation',name:N('autoSendMessage'),
variableDefinitions:allVars.map(([n,t,r,dv])=>({kind:'VariableDefinition',variable:V(n),type:T(t,r),defaultValue:dv,directives:[]})),
directives:[{kind:'Directive',name:N('offlineAction'),arguments:[]},{kind:'Directive',name:N('cache'),arguments:[]}],
selectionSet:{kind:'SelectionSet',selections:[{...field('sendMessage'),arguments:sendVars.map(([n])=>({kind:'Argument',name:N(n),value:V(n)})),
directives:[],selectionSet:{kind:'SelectionSet',selections:['id','clientMessageId','originalArrivalTime','status','messageType'].map(field).concat(replyTo?[{...field('quotedMessages'),selectionSet:{kind:'SelectionSet',selections:['messageId','sender','time','sharedRefId','replyChainId'].map(field)}}]:[])}}]}}]},
esc=s=>s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;'),
text=s=>esc(s).replace(/\r?\n/g,'<br>'),
// A URL becomes a link the way Teams' compose box makes one; trailing punctuation and an
// unbalanced `)` stay outside it, so "see https://x/a." links https://x/a.
link=u=>{const h=esc(u);return'<a href="'+h+'" itemtype="http://schema.skype.com/HyperLink" rel="noreferrer noopener" title="'+h+'" target="_blank" itemid="'+crypto.randomUUID()+'">'+h+'</a>'},
html=s=>s.split(/(https?:\/\/[^\s<>"]+)/i).map((x,i)=>{if(i%2==0)return text(x);let u=x.replace(/[.,;:!?']+$/,'');
while(u.endsWith(')')&&u.split('(').length<u.split(')').length)u=u.slice(0,-1).replace(/[.,;:!?']+$/,'');
return u.includes('://')&&!u.endsWith('//')?link(u)+text(x.slice(u.length)):text(x)}).join(''),
quote=quoteTarget?{messageId:quoteTarget.id,sender:quoteTarget.creator,time:quoteTarget.time,...quoteTarget.sharedRefId?{sharedRefId:quoteTarget.sharedRefId}:{},...quoteTarget.replyChainId?{replyChainId:quoteTarget.replyChainId}:{}}:null,
quoteHtml=quoteTarget?'<blockquote itemscope="" itemtype="http://schema.skype.com/Reply" itemid="'+esc(quoteTarget.id)+'"><strong itemprop="mri" itemid="'+esc(quoteTarget.creator)+'">'+esc(quoteTarget.name)+'</strong><span itemprop="time" itemid="'+String(quoteTarget.time)+'"></span><p itemprop="preview">'+esc(quoteTarget.preview)+'</p></blockquote>':'',
now=String(Date.now()),
message={replyChainId:null,clientMessageId:p.clientMessageId,content:quoteHtml+'<p>'+html(p.content)+'</p>',
computed:{amsReferences:[],cards:[],embeddedLinks:[],isExpanded:false,offlineAssets:[],mentions:[],onBehalfOf:[],urlPreview:null,appIdsToInstall:[],quotedMessages:quote?[quote]:[],blurHash:null},
files:[],importance:'Standard',messageType:'RichText/Html',originalArrivalTime:null,policyViolation:null,subject:'',deeplinks:[],meeting:null,
scheduledSendTime:null,targetedMsgRecipientId:null,forwardMessageIds:[],forwardMessageOriginalConvId:null,forwardedMessageContext:null,
forwardMessageRecipients:[],forwardAppIdsToInstall:[],forwardMessageCardContents:null,forwardPrivateReply:false,forwardTeamId:null,
isForwardedMessage:false,draftCreationTime:now,title:null,postType:null,replyPermission:null,fluidUrlPermissionInfo:null,fluidProperties:null,
crossPostChannels:[],crossPostId:null,sendPostAsEmail:null,shareToL1:null,sharedToMessageId:null,suggestedActions:null,from:null,hasEdit:false,
originalSendPipelineTime:now,overrideImDisplayNameT1:null,meetingChatType:null,sendPipelineThreadType:'Chats',isNewBotSession:false,
inMeetingPrivateChatContext:null},
variables={action:'Create',convId:p.chat,originalConvId:p.chat,correlationId:crypto.randomUUID(),searchSessionId:'',
sendFromChannel_ToBeRefactored:false,includeRepliesSummary:true,isBilateralChat:false,message,
offlineActionOptions:{queueId:'queue_'+p.chat,actionId:'send_'+p.clientMessageId,actionType:'send',pendingUploadIds:[]}};
if(core)variables.withChatNetworkFallback=true;
// From here on Teams may already have the message, so every failure is reported as unconfirmed.
try{const r=await Promise.race([client.mutate({mutation,variables}),new Promise(r=>setTimeout(r,20000))]),
m=r&&r.data&&r.data.sendMessage;if(!m||!m.id)return{error:'unconfirmed'};
if(replyTo&&(!Array.isArray(m.quotedMessages)||!m.quotedMessages.some(q=>q&&String(q.messageId)===replyTo&&String(q.sender)===quote.sender&&String(q.time)===String(quote.time))))return{error:'unconfirmed'};
return{id:String(m.id),clientMessageId:m.clientMessageId||p.clientMessageId,originalArrivalTime:m.originalArrivalTime||null,status:m.status||null,quotedMessageId:replyTo}}
catch(e){return{error:'unconfirmed'}}}
