const byId = id => document.getElementById(id);
function add(parent, tag, text = '') {
  const el = document.createElement(tag);
  el.textContent = text;
  parent.append(el);
  return el;
}
function table(parent, title, headers, rows, sortable = false) {
  const box = add(parent,'div');
  box.className = 'table-scroll';
  box.tabIndex = 0;
  const t = add(box,'table');
  add(t,'caption',title);
  const head = add(add(t,'thead'),'tr');
  const body = add(t,'tbody');
  function draw() {
    body.replaceChildren();
    for (const row of rows) {
      const tr = add(body,'tr');
      row.forEach((v,i) => {
        const cell = add(tr,i?'td':'th',v);
        if (!i) cell.scope='row';
        if (parent.id==='heat' && i && v!=='—') {
          const [p,n]=v.split('/').map(Number);
          cell.style.backgroundColor=p?'rgba(var(--heat-pass),'+(.1+.33*p/n)+')':'var(--heat-fail)';
        }
      });
    }
  }
  headers.forEach((name,i)=>{
    const th=add(head,'th');
    th.scope='col';
    if (!sortable) { th.textContent=name; return; }
    const btn=add(th,'button',name+' ↕');
    btn.onclick=()=>{
      const asc=th.getAttribute('aria-sort')!=='ascending';
      for (const h of head.children) h.removeAttribute('aria-sort');
      th.setAttribute('aria-sort',asc?'ascending':'descending');
      rows.sort((a,b)=>{
        const numeric=parseFloat(a[i])-parseFloat(b[i]);
        return (Number.isNaN(numeric)?String(a[i]).localeCompare(String(b[i]),'en',{numeric:true}):numeric)*(asc?1:-1);
      });
      draw();
    };
  });
  draw();
}
const unique = xs => [...new Set(xs)];
const passes = rs => rs.filter(r=>r.status==='pass').length;
const pct = x => (100*x).toFixed(1)+'%';
function interval(p,n) {
  const z=1.96, d=1+z*z/n, mid=(p+z*z/(2*n))/d;
  const delta=z*Math.sqrt((p*(1-p)+z*z/(4*n))/n)/d;
  return pct(Math.max(0,mid-delta))+' – '+pct(Math.min(1,mid+delta));
}
function show({summary,rows,routes,tasks}) {
  byId('progress').textContent=summary;
  table(byId('catalog'),'Scenarios',['Task','Category'],Object.entries(tasks));
  table(byId('catalog'),'Models',['Model','Desktops'],Object.entries(routes).map(([m,v])=>[m,v==='paired'?'Both':'Wayagent only']));
  const filters={};
  for(const key of ['campaign','model','backend','category','difficulty','rep']) {
    const label=add(byId('filters'),'label',key==='rep'?'Repetition':key[0].toUpperCase()+key.slice(1));
    const select=filters[key]=add(label,'select');
    if(key!=='campaign') select.add(new Option('All',''));
    for (const val of unique(rows.map(r=>r[key])).filter(v=>v!=null)) select.add(new Option(val,val));
    select.onchange=()=>{
      if (key==='campaign') {
        for(const [field,input] of Object.entries(filters)) if(field!=='campaign') input.value='';
      }
      render();
    };
  }
  function render(){
    const data=rows.filter(r=>Object.entries(filters).every(([k,s])=>!s.value||String(r[k])===s.value));
    const out=byId('tables'),heat=byId('heat');
    out.replaceChildren(); heat.replaceChildren();
    byId('count').textContent=data.length+' scored attempts · '+passes(data)+' passes';
    if(!data.length) return;
    const scores=[],tools=[],matrix=[],reliability=[];
    const ids=Object.keys(tasks).filter(id=>data.some(r=>r.task_id===id));
    const name=r=>r.model+' · '+(r.backend==='regular'?'Xvfb':'Wayagent');
    for(const group of unique(data.map(name))){
      const rs=data.filter(r=>name(r)===group),n=rs.length,p=passes(rs);
      const total=k=>rs.every(r=>r[k]!=null)?rs.reduce((a,r)=>a+r[k],0):null;
      const times=rs.map(r=>r.standard_s).sort((a,b)=>a-b);
      const tokens=total('generated_tokens');
      const median=(times[Math.floor((n-1)/2)]+times[Math.floor(n/2)])/2;
      scores.push([group,p+'/'+n,pct(p/n),interval(p/n,n),median.toFixed(2),times[Math.ceil(.95*n)-1],rs.filter(r=>r.status==='timeout').length,rs.filter(r=>r.status==='fail').length,tokens??'—',tokens?(1e5*p/tokens).toFixed(1):'—']);
      tools.push([group,...['tool_calls','screenshots','semantic','coordinates','stale','tool_errors'].map(k=>total(k)??'—')]);
      const repeated=ids.map(id=>rs.filter(r=>r.task_id===id)).filter(a=>a.length>2);
      if(repeated.length){
        const perfect=repeated.filter(a=>passes(a)===a.length).length;
        const zero=repeated.filter(a=>passes(a)===0).length;
        reliability.push([group,repeated.length,perfect,repeated.length-perfect-zero,zero]);
      }
      matrix.push([group,...ids.map(id=>{const a=rs.filter(r=>r.task_id===id);return a.length?passes(a)+'/'+a.length:'—';})]);
    }
    scores.sort((a,b)=>parseFloat(b[2])-parseFloat(a[2]));
    table(out,'Model leaderboard · select a heading to sort',['Model · desktop','Passes','Rate','95% interval','Median standard s','P95 standard s','Over the limit','Other failures','Generated tokens','Passes / 100k generated'],scores,true);
    table(out,'Interaction totals',['Model · desktop','Tool calls','Screenshots','Semantic','Coordinates','Stale states','Tool errors'],tools);
    if(reliability.length) table(out,'Repeatability · tasks with at least three scored trials',['Model · desktop','Tasks','Always passed','Mixed','Never passed'],reliability);
    table(heat,'Task success by desktop',['Model · desktop',...ids.map(id=>id.split('_')[0].toUpperCase())],matrix);
  }
  render();
}
fetch('./results.json').then(r=>r.json()).then(show).catch(()=>{
  byId('progress').textContent='Could not load the snapshot. The CSV download is available below.';
});
