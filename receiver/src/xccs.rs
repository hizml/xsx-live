// 微软的主机管理接口（xccs）和玩家在线状态接口。这里只用它们的只读部分：查一台主机当前的状态、
// 查这个账号正在哪台设备上用什么，用来判断有没有人在用主机。这个模块不发任何指令给主机。
// 主机状态接口的请求格式和回应字段见 OpenXbox/xbox-webapi-python 的 provider/smartglass 和它的测试样本；
// 在线状态接口见同一个库的 provider/presence
use crate::error::{Result,XboxError};
use serde::{Deserialize,Serialize};
use serde_json::Value;
use std::time::Duration;

const CONSOLE_STATUS_URL:&str="https://xccs.xboxlive.com/consoles";
const PRESENCE_URL:&str="https://userpresence.xboxlive.com/users/me?level=all";
// 在线状态明细：微软给好友列表用的接口，按账号取。Home Assistant 判断「在游戏中」用的就是它
const PEOPLE_URL:&str="https://peoplehub.xboxlive.com/users/me/people/xuids";
const REQUEST_TIMEOUT:Duration=Duration::from_secs(10);
// 原样记进日志的回应最长留这么多字节，免得异常回应撑大日志
const RAW_LOG_LIMIT:usize=3000;

#[derive(Debug,Clone,Default,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
pub struct ConsoleStatus{
 pub power_state:Option<String>,
 // 前台应用的 ID：实测停在主界面和有游戏在前台时都是空串，打开应用（例如 Netflix）时是「包族名!应用ID」
 pub focus_app_aumid:Option<String>,
 #[serde(default)]
 pub login_state:Option<String>,
 #[serde(default)]
 pub playback_state:Option<String>,
 // 接口自己的执行结果，例如 errorCode 是 OK
 #[serde(default)]
 status:Option<ApiStatus>,
}
#[derive(Debug,Clone,Default,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
struct ApiStatus{error_code:Option<String>}

impl ConsoleStatus{
 // 前台是不是有应用（注意：实测游戏不算，见 focus_app_aumid 的说明）
 pub fn is_in_use(&self)->bool{self.focus_app_aumid.as_deref().is_some_and(|aumid|!aumid.trim().is_empty())}
 // 接口自己有没有报错（errorCode 不是 OK）。报了错的话这份状态不可信
 pub fn is_trusted(&self)->bool{self.status.as_ref().is_none_or(|status|status.error_code.as_deref().is_none_or(|code|code=="OK"))}
 // 主机是不是处于正常开机
 pub fn is_on(&self)->bool{self.power_state.as_deref()==Some("On")}
}
// 一次成功的主机状态查询：解析出来的字段，加上原样的回应（记日志用，排查时能看到接口到底回了什么）
pub struct StatusReply{pub status:ConsoleStatus,pub raw:String}
// 回应压成一行；超过上限就截断，截在字符边界上
fn raw_line(body:&Value)->String{
 let text=body.to_string();
 if text.len()<=RAW_LOG_LIMIT{return text;}
 let mut cut=RAW_LOG_LIMIT;
 while !text.is_char_boundary(cut){cut-=1;}
 format!("{}…（共 {} 字节，已截断）",&text[..cut],text.len())
}
// 从接口的错误回应里取一个错误码，只用来记日志
fn error_code(body:&Value)->String{
 body.get("xerr").or_else(||body.get("errorCode")).map(|code|code.to_string()).unwrap_or_else(||"-".into())
}
// 这个账号的在线状态明细：每台设备上正在用的程序，带 isPrimary、isGame、state 这类字段。
// 请求格式见 OpenXbox/xbox-webapi-python 的 provider/people（peoplehub.xboxlive.com，契约版本 7）。
// 只要 presenceDetail 这一种装饰字段，不取昵称、头像这些资料
pub async fn people(auth_header:&str,user_id:&str)->Result<String>{
 let url=format!("{PEOPLE_URL}({user_id})/decoration/presenceDetail");
 Ok(raw_line(&get_json(auth_header,url,None,"7").await?))
}
// 发一个 GET 并把 JSON 回应解出来。接口自己报错（非 2xx）时只带上错误码
async fn get_json(auth_header:&str,url:String,skill_platform:Option<&str>,contract_version:&str)->Result<Value>{
 let mut request=reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build()?
  .get(url)
  .header("Authorization",auth_header)
  .header("x-xbl-contract-version",contract_version)
  .header("Accept-Language","en-US");
 if let Some(platform)=skill_platform{request=request.header("skillplatform",platform);}
 let response=request.send().await?;
 let status=response.status();
 let body:Value=response.json().await?;
 if !status.is_success(){return Err(XboxError::AuthError(format!("HTTP {status} code={}",error_code(&body))));}
 Ok(body)
}
// 查一台主机的当前状态。auth_header 用 XboxAuth::get_web_header，server_id 用主机列表里的 serverId
pub async fn console_status(auth_header:&str,server_id:&str)->Result<StatusReply>{
 let body=get_json(auth_header,format!("{CONSOLE_STATUS_URL}/{server_id}"),Some("RemoteManagement"),"4").await?;
 // 回应的字段直接放在最外层
 let status=serde_json::from_value(body.clone()).map_err(|e|XboxError::StreamError(format!("Console status parse: {e}")))?;
 Ok(StatusReply{status,raw:raw_line(&body)})
}
// 这个账号的在线状态：在哪台设备上在线、正在用什么。auth_header 用 XboxAuth::get_web_auth 的 header。
// 请求头和回应字段见微软 GDK 文档「Presence URIs」「GET (/users/me)」「PresenceRecord (JSON)」
pub async fn presence(auth_header:&str)->Result<String>{
 Ok(raw_line(&get_json(auth_header,PRESENCE_URL.to_owned(),None,"3").await?))
}

#[cfg(test)]
mod tests {
 use super::*;
 use serde_json::json;

 // OpenXbox/xbox-webapi-python 测试样本里的原样回应：主机在待机，进待机前前台是 Netflix
 const STANDBY_SAMPLE:&str=r#"{"status":{"errorCode":"OK","errorMessage":null},"powerState":"ConnectedStandby","playbackState":"Stopped","loginState":null,"focusAppAumid":"4DF9E0F8.Netflix_mcm4njqhnhss8!App","isTvConfigured":true,"digitalAssistantRemoteControlEnabled":true,"consoleStreamingEnabled":false,"remoteManagementEnabled":true}"#;

 #[test]
 fn raw_lines_are_capped_on_a_character_boundary(){
  assert_eq!(raw_line(&json!({"a":1})),"{\"a\":1}");
  let long=json!({"a":"字".repeat(RAW_LOG_LIMIT)});
  let line=raw_line(&long);
  assert!(line.starts_with(&long.to_string()[..RAW_LOG_LIMIT]),"前 3000 个字节原样保留");
  assert!(line.ends_with('）')&&line.contains("已截断"));
 }
 #[test]
 fn status_is_read_from_the_top_level_fields(){
  let status:ConsoleStatus=serde_json::from_str(STANDBY_SAMPLE).unwrap();
  assert_eq!(status.power_state.as_deref(),Some("ConnectedStandby"));
  assert!(status.is_in_use(),"待机样本里保留着进待机前的应用");
  assert!(status.is_trusted());
  assert!(!status.is_on(),"待机不是正常开机，即使前台字段有值");
 }
 #[test]
 fn an_empty_foreground_means_no_app_is_open(){
  let idle:ConsoleStatus=serde_json::from_str(r#"{"status":{"errorCode":"OK"},"powerState":"On","focusAppAumid":" "}"#).unwrap();
  assert!(!idle.is_in_use());
  assert!(idle.is_on());
  let app:ConsoleStatus=serde_json::from_str(r#"{"status":{"errorCode":"OK"},"powerState":"On","focusAppAumid":"Microsoft.Xbox.LiveTV_8wekyb3d8bbwe!Microsoft.Xbox.LiveTV.Application"}"#).unwrap();
  assert!(app.is_in_use());
 }
 #[test]
 fn a_reported_api_error_makes_the_status_untrusted(){
  let failed:ConsoleStatus=serde_json::from_str(r#"{"status":{"errorCode":"CurrentConsoleNotFound"},"powerState":"On","focusAppAumid":"x!y"}"#).unwrap();
  assert!(!failed.is_trusted(),"接口报了错，前台字段不可信");
  let no_status:ConsoleStatus=serde_json::from_str(r#"{"powerState":"On","focusAppAumid":""}"#).unwrap();
  assert!(no_status.is_trusted(),"没有 status 字段时按成功算");
 }
}
