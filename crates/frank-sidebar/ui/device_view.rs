
use crate::ui::devices::{DeviceSnapshot, Transport};
use crate::ui::kit;
#[derive(Clone, Debug, Default)] pub struct GpuView { pub util:f64 }
#[derive(Clone, Debug, Default)] pub struct BoxData { pub name:String, pub subtitle:String, pub reachable:bool, pub last_ok:Option<String>, pub swap:Option<(f64,f64)>, pub cache_gb:Option<f64>, pub cpu_hist:Vec<f64>, pub cores:Vec<f64>, pub load_avg:(f32,f32,f32), pub gpu:Option<GpuView>, pub vram:Option<(f64,f64)>, pub vram_shared:bool, pub mem:Option<(f64,f64)>, pub disk:Option<(f64,f64)>, pub disk_free_gb:Option<f64>, pub gate_slots:Option<(u32,u32)>, pub top_procs:Vec<(String,f64)>, pub error:Option<String> }
#[derive(Clone, Debug, Default)] pub struct DevicesView { pub boxes:Vec<BoxData>, pub header_right:String }
impl DevicesView {
 pub fn from_snapshots(xs:&[DeviceSnapshot])->Self {
  let mut v=Self{header_right:format!("{} {} · live",xs.len(),kit::plural(xs.len(),"device","devices")),..Self::default()};
  let mut seen=std::collections::HashSet::new();
  for x in xs { if !seen.insert(x.config.name.as_str()) { continue; } let r=x.report.as_ref();
   let local_device = matches!(x.config.transport, Transport::Socket);
   let subtitle = if local_device { "this device" } else if x.reachable { "ssh" } else { "unreachable" };
   let mut b=BoxData{name:x.name.clone(),subtitle:subtitle.into(),reachable:x.reachable,last_ok:crate::timestamp_label::clock_label(x.last_ok_ms),swap:None,cache_gb:None,cpu_hist:x.history.cpu.clone(),cores:vec![],load_avg:(0.,0.,0.),gpu:None,vram:None,vram_shared:false,mem:None,disk:None,disk_free_gb:None,gate_slots:None,top_procs:vec![],error:None};
   if let Some(r)=r { b.cores=r.cpu_per_core.iter().map(|n|*n as f64).collect(); b.mem=Some((r.mem_used_bytes as f64/1073741824.,r.mem_total_bytes as f64/1073741824.)); if r.swap_total_bytes>0 { b.swap=Some((r.swap_used_bytes as f64/1073741824.,r.swap_total_bytes as f64/1073741824.)); }
   if r.cache_bytes>0 { b.cache_gb=Some(r.cache_bytes as f64/1073741824.); }
   if let Some(d)=r.disks.iter().find(|d|d.mount=="/").or_else(||r.disks.iter().max_by_key(|d|d.total_bytes)){let used=(d.total_bytes-d.free_bytes) as f64/1073741824.;let total=d.total_bytes as f64/1073741824.;let free=d.free_bytes as f64/1073741824.;b.disk=Some((used,total));b.disk_free_gb=Some(free);}
   if let Some(g)=&r.gpu{b.vram=Some((g.mem_used_mib as f64/1024.,g.mem_total_mib as f64/1024.));b.vram_shared=g.mem_total_mib as f64/1024. >= r.mem_total_bytes as f64/1073741824.;b.gpu=g.util_pct.map(|pct| GpuView{util:pct as f64/100.});} b.load_avg=r.load_avg; b.gate_slots=r.gate_slots; b.top_procs=r.processes.iter().map(|p|(p.name.clone(),p.cpu_pct as f64)).collect();b.top_procs.sort_by(|a,b|b.1.total_cmp(&a.1));b.top_procs.truncate(5); }
   b.error=x.error.clone().or_else(|| r.is_none().then(|| "no report".to_owned())); v.boxes.push(b); }
  v
 }
}

