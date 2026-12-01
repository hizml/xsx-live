// 微软的玩家在线状态接口：这个账号此刻在哪台设备上用着什么程序。只用它判断「有没有人在用主机」，
// 这个模块不发任何指令给主机。请求和回应的结构有微软官方文档：GDK 的 Xbox Live REST 参考里
// 「Presence URIs」「GET (/users/me)」「PresenceRecord (JSON)」「DeviceRecord (JSON)」「TitleRecord (JSON)」。
// 真机上量到的三种情况（2026-12-01）：主机夜里自己醒来、没人在 → Offline；开着机停在主界面 →
// Online，只有 Home 一条，placement 是 Background；进了游戏 → 多出一条游戏，placement 是 Full。
use crate::error::{Result,XboxError};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

const PRESENCE_URL:&str="https://userpresence.xboxlive.com/users/me?level=all";
const REQUEST_TIMEOUT:Duration=Duration::from_secs(10);
// 原样记进日志的回应最长留这么多字节，免得异常回应撑大日志
const RAW_LOG_LIMIT:usize=3000;
// 账号可能同时登录在手机、电脑上，只有这些类型的设备才是主机（文档里的取值：D 是 Xbox One，Scarlett 是 Series X|S）
const CONSOLE_DEVICE_TYPES:[&str;3]=["Scarlett","XboxOne","D"];

#[derive(Debug,Clone,Default,Deserialize)]
#[serde(rename_all="camelCase",default)]
pub struct Presence{
 pub state:String,
 pub devices:Vec<Device>,
}
#[derive(Debug,Clone,Default,Deserialize)]
#[serde(rename_all="camelCase",default)]
pub struct Device{
 // 字段名是 type，和 Rust 的关键字冲突，单独指定
 #[serde(rename="type")]
 pub device_type:String,
 pub titles:Vec<Title>,
}
#[derive(Debug,Clone,Default,Deserialize)]
#[serde(rename_all="camelCase",default)]
pub struct Title{
 pub name:String,
 // full：占着前台；background、fill、snapped：不在前台或只占一部分
 pub placement:String,
 // active 或 inactive
 pub state:String,
}
impl Title{
 // 这个程序是不是占着前台、正在活动。接口回的值大小写不固定，按不区分大小写比
 fn is_foreground(&self)->bool{self.placement.eq_ignore_ascii_case("Full")&&self.state.eq_ignore_ascii_case("Active")}
}
// 一行摘要，记日志用，例如「Online Scarlett: Home[Background/Active], Grand Theft Auto VI[Full/Active]」
pub fn summary(presence:&Presence)->String{
 let devices:Vec<String>=presence.devices.iter().map(|device|{
  let titles:Vec<String>=device.titles.iter().map(|title|format!("{}[{}/{}]",title.name,title.placement,title.state)).collect();
  format!("{}: {}",device.device_type,titles.join(", "))
 }).collect();
 format!("{} {}",presence.state,devices.join(" | "))
}

// 有没有人在用主机：账号在线，并且某台主机类设备上有一个程序占着前台。
// 停在主界面时主界面那条是 Background，不算；主机夜里自己醒来、没人在时账号是 Offline，也不算。
pub fn is_in_use(presence:&Presence)->bool{
 presence.state.eq_ignore_ascii_case("Online")&&presence.devices.iter().any(|device|{
  CONSOLE_DEVICE_TYPES.iter().any(|kind|device.device_type.eq_ignore_ascii_case(kind))&&device.titles.iter().any(Title::is_foreground)
 })
}
// 回应压成一行；超过上限就截断，截在字符边界上
fn raw_line(body:&Value)->String{
 let text=body.to_string();
 if text.len()<=RAW_LOG_LIMIT{return text;}
 let mut cut=RAW_LOG_LIMIT;
 while !text.is_char_boundary(cut){cut-=1;}
 format!("{}…（共 {} 字节，已截断）",&text[..cut],text.len())
}
// 一次成功的查询：解析出来的在线状态，加上原样的回应（记日志用）
pub struct Reply{pub presence:Presence,pub raw:String}
// 查这个账号的在线状态。auth_header 用 XboxAuth::get_web_header。回应不是 JSON 时只报状态码和长度，不记内容
pub async fn fetch(auth_header:&str)->Result<Reply>{
 let response=reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build()?
  .get(PRESENCE_URL)
  .header("Authorization",auth_header)
  .header("x-xbl-contract-version","3")
  .header("Accept","application/json")
  .header("Accept-Language","en-US")
  .send().await?;
 let status=response.status();
 let text=response.text().await?;
 let Ok(body)=serde_json::from_str::<Value>(&text) else{return Err(XboxError::AuthError(format!("Presence HTTP {status} body is not JSON ({} chars)",text.chars().count())));};
 if !status.is_success(){return Err(XboxError::AuthError(format!("Presence HTTP {status} code={}",body.get("error").or_else(||body.get("XErr")).map(|x|x.to_string()).unwrap_or_else(||"-".into()))));}
 let presence=serde_json::from_value(body.clone()).map_err(|e|XboxError::StreamError(format!("Presence parse: {e}")))?;
 Ok(Reply{presence,raw:raw_line(&body)})
}

#[cfg(test)]
mod tests {
 use super::*;
 use serde_json::json;
 // 下面三份都是真机日志里的原样回应（2026-12-01），账号标识换成了示例值
 const SELF_WAKE:&str=r#"{"lastSeen":{"deviceType":"Scarlett","timestamp":"2026-11-30T14:28:14.3403458","titleId":"750323071","titleName":"Home"},"state":"Offline","xuid":"2535000000000000"}"#;
 const HOME_SCREEN:&str=r#"{"devices":[{"titles":[{"id":"750323071","lastModified":"2026-12-01T05:10:16.380639","name":"Home","placement":"Background","state":"Active"}],"type":"Scarlett"}],"state":"Online","xuid":"2535000000000000"}"#;
 const IN_GAME:&str=r#"{"devices":[{"titles":[{"id":"750323071","lastModified":"2026-12-01T05:31:14.9199631","name":"Home","placement":"Background","state":"Active"},{"activity":{"richPresence":"Exploring Gellhorn"},"id":"2035456122","lastModified":"2026-12-01T05:32:13.948021","name":"Grand Theft Auto VI","placement":"Full","state":"Active"}],"type":"Scarlett"}],"state":"Online","xuid":"2535000000000000"}"#;

 fn parse(text:&str)->Presence{serde_json::from_str(text).unwrap()}
 #[test]
 fn only_a_foreground_title_on_a_console_counts_as_in_use(){
  assert!(!is_in_use(&parse(SELF_WAKE)),"主机自己醒来、没人在：账号离线");
  assert!(!is_in_use(&parse(HOME_SCREEN)),"停在主界面：主界面在后台，不算有人在用");
  assert!(is_in_use(&parse(IN_GAME)),"游戏占着前台");
 }
 #[test]
 fn other_devices_and_background_titles_do_not_count(){
  // 手机上的 Xbox 应用让账号在线，但那不是主机
  let phone=r#"{"devices":[{"titles":[{"name":"Xbox","placement":"Full","state":"Active"}],"type":"Android"}],"state":"Online"}"#;
  assert!(!is_in_use(&parse(phone)));
  // 挂在后台的游戏（快速恢复）不算在前台
  let suspended=r#"{"devices":[{"titles":[{"name":"Home","placement":"Background","state":"Active"},{"name":"Some Game","placement":"Background","state":"Active"}],"type":"Scarlett"}],"state":"Online"}"#;
  assert!(!is_in_use(&parse(suspended)));
  // 主机类设备的其他写法和大小写
  let one=r#"{"devices":[{"titles":[{"name":"Netflix","placement":"full","state":"active"}],"type":"D"}],"state":"online"}"#;
  assert!(is_in_use(&parse(one)),"打开应用也算，值的大小写不固定");
  let inactive=r#"{"devices":[{"titles":[{"name":"Netflix","placement":"Full","state":"Inactive"}],"type":"XboxOne"}],"state":"Online"}"#;
  assert!(!is_in_use(&parse(inactive)));
 }
 #[test]
 fn missing_fields_parse_as_empty_and_the_summary_is_one_line(){
  let empty:Presence=serde_json::from_str("{}").unwrap();
  assert!(!is_in_use(&empty));
  assert_eq!(summary(&empty)," ");
  assert_eq!(summary(&parse(IN_GAME)),"Online Scarlett: Home[Background/Active], Grand Theft Auto VI[Full/Active]");
 }
 #[test]
 fn raw_lines_are_capped_on_a_character_boundary(){
  let long=json!({"a":"字".repeat(RAW_LOG_LIMIT)});
  let line=raw_line(&long);
  assert!(line.starts_with(&long.to_string()[..RAW_LOG_LIMIT]),"前 3000 个字节原样保留");
  assert!(line.ends_with('）')&&line.contains("已截断"));
 }
}
