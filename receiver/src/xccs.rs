// 微软的主机管理接口（xccs）。这里只用它的只读部分：查一台主机当前的状态，
// 用来判断有没有人在用（前台是不是有游戏或应用）。这个模块不发任何指令给主机。
// 请求格式和回应的字段见 OpenXbox/xbox-webapi-python 的 provider/smartglass 和它的测试样本
use crate::error::{Result,XboxError};
use serde::{Deserialize,Serialize};
use serde_json::Value;
use std::time::Duration;

const CONSOLE_STATUS_URL:&str="https://xccs.xboxlive.com/consoles";
const REQUEST_TIMEOUT:Duration=Duration::from_secs(10);

#[derive(Debug,Clone,Default,Serialize,Deserialize)]
#[serde(rename_all="camelCase")]
pub struct ConsoleStatus{
 pub power_state:Option<String>,
 // 前台应用的 ID：在主界面是空串，有游戏或应用在前台时是「包族名!应用ID」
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
 // 前台是不是有游戏或应用
 pub fn is_in_use(&self)->bool{self.focus_app_aumid.as_deref().is_some_and(|aumid|!aumid.trim().is_empty())}
 // 接口自己有没有报错（errorCode 不是 OK）。报了错的话这份状态不可信
 pub fn is_trusted(&self)->bool{self.status.as_ref().is_none_or(|status|status.error_code.as_deref().is_none_or(|code|code=="OK"))}
 // 主机是不是处于正常开机
 pub fn is_on(&self)->bool{self.power_state.as_deref()==Some("On")}
}
// 从接口的错误回应里取一个错误码，只用来记日志
fn error_code(body:&Value)->String{
 body.get("xerr").or_else(||body.get("errorCode")).map(|code|code.to_string()).unwrap_or_else(||"-".into())
}
// 查一台主机的当前状态。auth_header 用 XboxAuth::get_management_header，server_id 用主机列表里的 serverId
pub async fn console_status(auth_header:&str,server_id:&str)->Result<ConsoleStatus>{
 let client=reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build()?;
 let response=client.get(format!("{CONSOLE_STATUS_URL}/{server_id}"))
  .header("Authorization",auth_header)
  .header("x-xbl-contract-version","4")
  .header("skillplatform","RemoteManagement")
  .header("Accept-Language","en-US")
  .send().await?;
 let status=response.status();
 let body:Value=response.json().await?;
 if !status.is_success(){return Err(XboxError::AuthError(format!("Console status HTTP {status} code={}",error_code(&body))));}
 // 回应的字段直接放在最外层
 serde_json::from_value(body).map_err(|e|XboxError::StreamError(format!("Console status parse: {e}")))
}

#[cfg(test)]
mod tests {
 use super::*;

 // OpenXbox/xbox-webapi-python 测试样本里的原样回应：主机在待机，进待机前前台是 Netflix
 const STANDBY_SAMPLE:&str=r#"{"status":{"errorCode":"OK","errorMessage":null},"powerState":"ConnectedStandby","playbackState":"Stopped","loginState":null,"focusAppAumid":"4DF9E0F8.Netflix_mcm4njqhnhss8!App","isTvConfigured":true,"digitalAssistantRemoteControlEnabled":true,"consoleStreamingEnabled":false,"remoteManagementEnabled":true}"#;

 #[test]
 fn status_is_read_from_the_top_level_fields(){
  let status:ConsoleStatus=serde_json::from_str(STANDBY_SAMPLE).unwrap();
  assert_eq!(status.power_state.as_deref(),Some("ConnectedStandby"));
  assert!(status.is_in_use(),"待机样本里保留着进待机前的应用");
  assert!(status.is_trusted());
  assert!(!status.is_on(),"待机不是正常开机，即使前台字段有值");
 }
 #[test]
 fn an_empty_foreground_means_nobody_opened_a_game_or_app(){
  let idle:ConsoleStatus=serde_json::from_str(r#"{"status":{"errorCode":"OK"},"powerState":"On","focusAppAumid":" "}"#).unwrap();
  assert!(!idle.is_in_use());
  assert!(idle.is_on());
  let game:ConsoleStatus=serde_json::from_str(r#"{"status":{"errorCode":"OK"},"powerState":"On","focusAppAumid":"Microsoft.Xbox.LiveTV_8wekyb3d8bbwe!Microsoft.Xbox.LiveTV.Application"}"#).unwrap();
  assert!(game.is_in_use());
 }
 #[test]
 fn a_reported_api_error_makes_the_status_untrusted(){
  let failed:ConsoleStatus=serde_json::from_str(r#"{"status":{"errorCode":"CurrentConsoleNotFound"},"powerState":"On","focusAppAumid":"x!y"}"#).unwrap();
  assert!(!failed.is_trusted(),"接口报了错，前台字段不可信");
  let no_status:ConsoleStatus=serde_json::from_str(r#"{"powerState":"On","focusAppAumid":""}"#).unwrap();
  assert!(no_status.is_trusted(),"没有 status 字段时按成功算");
 }
}
