use crate::error::{Result,XboxError};
use chrono::{DateTime,Utc};
use serde_json::{Value,json};
use std::{path::PathBuf,os::unix::fs::OpenOptionsExt,io::Write,sync::atomic::{AtomicBool,Ordering},time::Duration};
// 向 XSTS 申请令牌时声明的用途。不同用途各发各的令牌，不能混用；续期时整张表一起换。
// 串流那个是必需的；网页那个拿不到只记日志（见 refresh），主机状态和在线状态就都查不了。
// 在线状态接口用的是网页这个令牌，不是单独的一种：实测单独申请会被拒，
// OpenXbox/xbox-webapi-python 的在线状态、好友、资料接口也都用同一个网页令牌
#[derive(Clone, Copy)]
struct RelyingParty{name:&'static str,relying_party:&'static str,token_key:&'static str,expires_key:&'static str,is_required:bool}
const TOKENS:[RelyingParty;2]=[
 RelyingParty{name:"streaming",relying_party:"http://gssv.xboxlive.com/",token_key:"xsts_token",expires_key:"expires_at",is_required:true},
 RelyingParty{name:"web",relying_party:"http://xboxlive.com",token_key:"xbl_token",expires_key:"xbl_expires_at",is_required:false},
];
const STREAMING:RelyingParty=TOKENS[0];
// 令牌剩余不到这么多秒就续期
const TOKEN_REFRESH_MARGIN_SECONDS:i64=300;
#[derive(Clone)]
pub struct XboxAuth { path:PathBuf }
// 拿去调「网页」类接口的两样东西：授权头和这个账号的 XUID
pub struct WebAuth{pub header:String,pub user_id:Option<String>}
// 凭据文件的互斥锁。续期和「管理页登录成功后整体替换凭据」都要拿它，
// 避免新的凭据被一次尚未结束的续期覆盖回去
static SESSION_LOCK:tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
// 升级前存的凭据里没有网页令牌。启动后第一次用到时补申请一次，
// 之后只跟着串流令牌一起续期，不会因为拿不到而每分钟去申请
static NEEDS_OPTIONAL_TOKENS:AtomicBool=AtomicBool::new(true);
// 令牌离过期还有多少秒。读不出来按已过期算
fn remaining_seconds(expires_at:&Value)->i64{
 expires_at.as_str().and_then(|s|DateTime::parse_from_rfc3339(s).ok()).map(|t|t.timestamp()-Utc::now().timestamp()).unwrap_or(0)
}
// 「XBL3.0」授权头，主机管理和在线状态接口都按这个格式带网页令牌。格式见 OpenXbox/xbox-webapi-python 的 api/client.py
fn xbl3_header(user_hash:Option<&str>,token:Option<&str>)->Option<String>{
 Some(format!("XBL3.0 x={};{}",user_hash?,token?))
}
impl XboxAuth {
 pub fn new()->Self{Self{path:std::env::var_os("XBOX_AUTH_FILE").map(PathBuf::from).unwrap_or_else(||PathBuf::from("/auth/session.json"))}}
 // 测试用：指定凭据文件的位置
 #[cfg(test)]
 pub(crate) fn at(path:impl Into<PathBuf>)->Self{Self{path:path.into()}}
 fn read(&self)->Result<Value>{Ok(serde_json::from_slice(&std::fs::read(&self.path)?)?)}
 fn save(&self,d:&Value)->Result<()>{
  let tmp=self.path.with_extension(format!("tmp-{}",std::process::id()));
  let mut f=std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
  let result=(||->Result<()>{f.write_all(&serde_json::to_vec(d)?)?;f.sync_all()?;std::fs::rename(&tmp,&self.path)?;Ok(())})();
  if result.is_err(){let _=std::fs::remove_file(&tmp);}result
 }
 pub async fn load_cached_tokens(&self)->Result<bool>{
  let d=self.read()?;Ok(d["refresh_token"].is_string()&&d["client_id"].is_string())
 }
 // 回应按 JSON 解析；不是 JSON 时只记状态码和长度，不记内容（怕带出令牌）
 async fn json_response(r:reqwest::Response)->Result<Value>{
  let status=r.status();let text=r.text().await?;
  let Ok(body)=serde_json::from_str::<Value>(&text) else{return Err(XboxError::AuthError(format!("HTTP {status} body is not JSON ({} chars)",text.chars().count())));};
  if !status.is_success(){return Err(XboxError::AuthError(format!("HTTP {} code={}",status,body.get("error").or_else(||body.get("XErr")).map(|x|x.to_string()).unwrap_or_else(||"unknown".into()))));}Ok(body)
 }
 async fn refresh(&self,d:&mut Value)->Result<()>{
  let client=reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
  let access=self.oauth_access_token(d,&client).await?;
  let user=Self::user_token(&client,&access).await?;
  for party in TOKENS{
   match Self::xsts_token(&client,&user,party.relying_party).await{
    Ok(token) if party.is_required&&!token["DisplayClaims"]["xui"][0]["uhs"].is_string()=>return Err(XboxError::AuthError("Xbox streaming response incomplete".into())),
    Ok(token)=>{
     d[party.token_key]=token["Token"].clone();d[party.expires_key]=token["NotAfter"].clone();
     // 串流令牌的声明里带着账号的 XUID，查在线状态明细要用
     if party.is_required{d["user_hash"]=token["DisplayClaims"]["xui"][0]["uhs"].clone();d["user_id"]=token["DisplayClaims"]["xui"][0]["xid"].clone();}
    },
    Err(e) if party.is_required=>return Err(e),
    // 可选的令牌拿不到不耽误串流，把旧的去掉，对应的功能这次就用不了
    Err(e)=>{
     if let Some(fields)=d.as_object_mut(){fields.remove(party.token_key);fields.remove(party.expires_key);}
     crate::log!("AUTH token unavailable name={} error={e}",party.name);
    }
   }
  }
  self.save(d)?;
  crate::log!("AUTH refreshed=true");Ok(())
 }
 // 用长期令牌换一个短期的访问令牌，顺带把轮换后的长期令牌存回去
 async fn oauth_access_token(&self,d:&mut Value,client:&reqwest::Client)->Result<String>{
  let id=d["client_id"].as_str().ok_or_else(||XboxError::AuthError("Missing OAuth client ID".into()))?.to_owned();
  let refresh=d["refresh_token"].as_str().ok_or_else(||XboxError::AuthError("Missing refresh authorization".into()))?.to_owned();
  let scope=d["scope"].as_str().unwrap_or("xboxlive.signin openid profile offline_access").to_owned();
  let r=client.post("https://login.microsoftonline.com/consumers/oauth2/v2.0/token").form(&[("client_id",id.as_str()),("grant_type","refresh_token"),("refresh_token",refresh.as_str()),("scope",scope.as_str())]).send().await?;
  let m=Self::json_response(r).await?;
  if let Some(v)=m.get("refresh_token"){d["refresh_token"]=v.clone();self.save(d)?;}
  m["access_token"].as_str().map(str::to_owned).ok_or_else(||XboxError::AuthError("OAuth access response missing".into()))
 }
 // 访问令牌换成 Xbox 的用户令牌
 async fn user_token(client:&reqwest::Client,access:&str)->Result<String>{
  let body=json!({"Properties":{"AuthMethod":"RPS","SiteName":"user.auth.xboxlive.com","RpsTicket":format!("d={access}")},"RelyingParty":"http://auth.xboxlive.com","TokenType":"JWT"});
  let u=Self::json_response(client.post("https://user.auth.xboxlive.com/user/authenticate").header("x-xbl-contract-version","1").json(&body).send().await?).await?;
  u["Token"].as_str().map(str::to_owned).ok_or_else(||XboxError::AuthError("Xbox user response missing".into()))
 }
 // 用户令牌按指定用途换成 XSTS 令牌。回应里有 Token、NotAfter、DisplayClaims
 async fn xsts_token(client:&reqwest::Client,user_token:&str,relying_party:&str)->Result<Value>{
  let body=json!({"Properties":{"SandboxId":"RETAIL","UserTokens":[user_token]},"RelyingParty":relying_party,"TokenType":"JWT"});
  let x=Self::json_response(client.post("https://xsts.auth.xboxlive.com/xsts/authorize").header("x-xbl-contract-version","1").json(&body).send().await?).await?;
  if !x["Token"].is_string()||!x["NotAfter"].is_string(){return Err(XboxError::AuthError("Xbox authorization response incomplete".into()));}
  Ok(x)
 }
 // 读出凭据。几个令牌是一起换的，所以按串流令牌的过期时间决定要不要续期；
 // force 用于可选令牌启动后的第一次补申请
 async fn credentials(&self,force:bool)->Result<Value>{
  let _session=SESSION_LOCK.lock().await;let mut d=self.read()?;
  let is_due=remaining_seconds(&d[STREAMING.expires_key])<TOKEN_REFRESH_MARGIN_SECONDS||!d[STREAMING.token_key].is_string();
  if force||is_due{self.refresh(&mut d).await?;}
  Ok(d)
 }
 pub async fn get_auth_header(&self)->Result<String>{
  let d=self.credentials(false).await?;
  d[STREAMING.token_key].as_str().map(str::to_owned).ok_or_else(||XboxError::AuthError("Streaming authorization unavailable".into()))
 }
 // 网页令牌的授权头和账号的 XUID：主机管理接口（xccs）、玩家在线状态接口、在线状态明细接口都用它
 pub async fn get_web_auth(&self)->Result<WebAuth>{
  let d=self.optional().await?;
  Ok(WebAuth{header:Self::xbl3(&d,&TOKENS[1],"Web")?,user_id:d["user_id"].as_str().map(str::to_owned)})
 }
 async fn optional(&self)->Result<Value>{self.credentials(NEEDS_OPTIONAL_TOKENS.swap(false,Ordering::Relaxed)).await}
 fn xbl3(d:&Value,party:&RelyingParty,what:&str)->Result<String>{
  xbl3_header(d["user_hash"].as_str(),d[party.token_key].as_str()).ok_or_else(||XboxError::AuthError(format!("{what} authorization unavailable")))
 }
 // 用登录流程拿到的新凭据整体替换凭据文件，旧的续期信息一并丢弃
 pub async fn store_session(&self,client_id:&str,refresh_token:&str,scope:&str)->Result<()>{
  let _session=SESSION_LOCK.lock().await;
  self.save(&json!({"client_id":client_id,"refresh_token":refresh_token,"scope":scope}))
 }
}

#[cfg(test)]
mod tests {
 use super::*;

 #[test]
 fn xbl3_header_follows_the_xbox_live_format(){
  assert_eq!(xbl3_header(Some("12345"),Some("token.abc")).as_deref(),Some("XBL3.0 x=12345;token.abc"));
  assert!(xbl3_header(Some("12345"),None).is_none(),"没有令牌就给不出授权头");
  assert!(xbl3_header(None,Some("token.abc")).is_none(),"没有用户标识就给不出授权头");
 }

 #[test]
 fn expiry_is_the_remaining_seconds_and_unreadable_means_expired(){
  let soon=json!({"NotAfter":(chrono::Utc::now()+chrono::Duration::seconds(120)).to_rfc3339()});
  assert!((60..=120).contains(&remaining_seconds(&soon["NotAfter"])));
  assert_eq!(remaining_seconds(&Value::Null),0);
  assert_eq!(remaining_seconds(&json!("not a date")),0);
 }
}
