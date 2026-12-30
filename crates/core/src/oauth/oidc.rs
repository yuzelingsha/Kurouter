use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature;
use serde_json::Value;

// Retry only the read-only identity metadata request after a transient
// transport or server failure. Never exchange the rotated grant twice.
async fn identity_metadata(client: &reqwest::Client, url: &str) -> Result<Value> {
    let first = super::get_json(client, url).await;
    let retry = first.as_ref().err().is_some_and(|e| {
        e.downcast_ref::<super::LoginError>()
            .is_some_and(|e| e.status >= 500)
            || e.is::<super::TransportFailure>()
    });
    if retry {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        return super::json_request_timeout(client.get(url), std::time::Duration::from_secs(8))
            .await;
    }
    first
}

pub(crate) async fn validate_id(
    client: &reqwest::Client,
    token: &str,
    client_id: &str,
    nonce: Option<&str>,
) -> Result<Value> {
    let parts: Vec<_> = token.split('.').collect();
    ensure!(
        parts.len() == 3 && token.len() <= 32768,
        "账号身份凭据格式不正确"
    );
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0])?)
        .map_err(|_| anyhow::anyhow!("身份凭据头格式不正确"))?;
    ensure!(
        header["alg"].as_str() == Some("RS256"),
        "账号身份签名算法不受支持"
    );
    let kid = header["kid"].as_str().context("账号身份签名缺少密钥标识")?;
    let discovery = identity_metadata(
        client,
        "https://auth.openai.com/.well-known/openid-configuration",
    )
    .await?;
    ensure!(
        discovery["issuer"].as_str() == Some("https://auth.openai.com"),
        "账号身份签发方不正确"
    );
    let endpoint = discovery["jwks_uri"]
        .as_str()
        .context("官方登录服务没有提供身份签名密钥")?;
    super::official_openai_url(endpoint)?;
    let keys = identity_metadata(client, endpoint).await?;
    let jwk = keys["keys"]
        .as_array()
        .context("身份签名密钥格式不正确")?
        .iter()
        .find(|k| k["kid"].as_str() == Some(kid) && k["kty"].as_str() == Some("RSA"))
        .context("账号身份签名密钥不匹配")?;
    let n = URL_SAFE_NO_PAD.decode(jwk["n"].as_str().context("身份签名密钥缺少参数")?)?;
    let e = URL_SAFE_NO_PAD.decode(jwk["e"].as_str().context("身份签名密钥缺少参数")?)?;
    let sig = URL_SAFE_NO_PAD.decode(parts[2])?;
    signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(
            &signature::RSA_PKCS1_2048_8192_SHA256,
            format!("{}.{}", parts[0], parts[1]).as_bytes(),
            &sig,
        )
        .map_err(|_| anyhow::anyhow!("账号身份签名校验失败"))?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1])?)
        .map_err(|_| anyhow::anyhow!("账号身份内容格式不正确"))?;
    ensure!(
        claims["iss"].as_str() == Some("https://auth.openai.com"),
        "账号身份签发方不正确"
    );
    let audience = claims["aud"].as_str() == Some(client_id)
        || claims["aud"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(client_id)));
    ensure!(audience, "账号身份所属客户端不匹配");
    ensure!(
        claims
            .get("azp")
            .is_none_or(|v| v.as_str() == Some(client_id)),
        "账号身份授权方不匹配"
    );
    if claims["aud"].as_array().is_some_and(|a| a.len() > 1) {
        ensure!(
            claims["azp"].as_str() == Some(client_id),
            "多客户端身份缺少授权方标识"
        );
    }
    let now = super::unix_time();
    ensure!(
        claims["exp"].as_u64().is_some_and(|e| e > now),
        "账号身份凭据已经过期"
    );
    ensure!(
        claims["nbf"].as_u64().is_none_or(|t| t <= now + 30),
        "账号身份凭据尚未生效"
    );
    if let Some(nonce) = nonce {
        ensure!(
            claims["nonce"]
                .as_str()
                .is_some_and(|s| super::equal(s.as_bytes(), nonce.as_bytes())),
            "账号身份与本次登录不匹配"
        );
    }
    ensure!(
        claims["sub"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 512),
        "账号身份缺少用户标识"
    );
    Ok(claims)
}
