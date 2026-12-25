//! HTTPS 인증서. 서버가 이 컴퓨터에만 있는 로컬 인증기관(CA)을 한 번 만들고, 켤 때마다 지금 IP에 맞는 서버 인증서를 새로 발급한다.
//! 접속하는 기기에 `ca.crt`를 한 번 설치하면 경고 없이 열린다. `ca.key`는 이 컴퓨터 밖으로 내보내면 안 된다.
//! 공인 인증서(도메인)가 있으면 TLS_CERT, TLS_KEY로 그 파일을 쓴다.

use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, NameConstraints,
};
use std::{
    io::Write,
    net::{IpAddr, UdpSocket},
    path::Path,
    sync::Arc,
};
use time::{Duration, OffsetDateTime};

pub struct Tls {
    pub cert_pem: String,
    pub key_pem: String,
    /// 접속하는 기기에 설치할 공개 인증서. 공인 인증서를 쓰면 없다.
    pub ca_pem: Option<String>,
    /// 인증서에 적은 접속 주소
    pub names: Vec<String>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// 이 컴퓨터가 내부망에서 쓰는 IP. UDP `connect`는 아무것도 보내지 않고 나갈 주소만 정한다.
fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

fn local_names() -> Vec<String> {
    let mut names = vec!["localhost".to_string(), "127.0.0.1".into(), "::1".into()];
    names.extend(lan_ip().map(|ip| ip.to_string()));
    let host = std::process::Command::new("hostname").output().ok().and_then(|o| String::from_utf8(o.stdout).ok()).unwrap_or_default();
    let host = host.trim().to_ascii_lowercase();
    if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
        let short = host.strip_suffix(".local").unwrap_or(&host);
        if !short.contains('.') {
            names.push(format!("{short}.local"));
        }
    }
    names
}

/// 키가 새어 나가도 바깥 사이트를 흉내 낼 수 없게, 이 인증기관은 내부망 주소에만 인증서를 줄 수 있다
fn ca_params() -> Result<CertificateParams, String> {
    let mut p = CertificateParams::new(Vec::<String>::new()).map_err(err)?;
    p.distinguished_name.push(DnType::CommonName, "강의도구 로컬 인증기관");
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let now = OffsetDateTime::now_utc();
    (p.not_before, p.not_after) = (now - Duration::days(1), now + Duration::days(3650));
    let v4 = |a: [u8; 4], bits: u32| GeneralSubtree::IpAddress(CidrSubnet::V4(a, (u32::MAX << (32 - bits)).to_be_bytes()));
    let v6 = |first: u128, bits: u32| GeneralSubtree::IpAddress(CidrSubnet::V6(first.to_be_bytes(), (u128::MAX << (128 - bits)).to_be_bytes()));
    p.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![
            GeneralSubtree::DnsName("localhost".into()),
            GeneralSubtree::DnsName("local".into()),
            v4([127, 0, 0, 0], 8),
            v4([10, 0, 0, 0], 8),
            v4([172, 16, 0, 0], 12),
            v4([192, 168, 0, 0], 16),
            v4([169, 254, 0, 0], 16),
            v4([100, 64, 0, 0], 10),
            v6(1, 128),
            v6(0xfc00 << 112, 7),
        ],
        excluded_subtrees: vec![],
    });
    Ok(p)
}

/// 비밀 파일: 만들 때부터 본인만 읽을 수 있게 한다
fn write_secret(path: &Path, text: &str) -> Result<(), String> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path).and_then(|mut f| f.write_all(text.as_bytes())).map_err(|e| format!("{}: {e}", path.display()))
}

/// `dir`의 CA를 읽거나 만들고, 서버 인증서를 발급한다
pub fn local(dir: &Path) -> Result<Tls, String> {
    let (crt, key) = (dir.join("ca.crt"), dir.join("ca.key"));
    if !crt.exists() || !key.exists() {
        std::fs::create_dir_all(dir).map_err(err)?;
        let ca_key = KeyPair::generate().map_err(err)?;
        let ca = ca_params()?.self_signed(&ca_key).map_err(err)?;
        let _ = (std::fs::remove_file(&crt), std::fs::remove_file(&key));
        write_secret(&key, &ca_key.serialize_pem())?;
        std::fs::write(&crt, ca.pem()).map_err(err)?;
    }
    let ca_pem = std::fs::read_to_string(&crt).map_err(err)?;
    let ca_key = KeyPair::from_pem(&std::fs::read_to_string(&key).map_err(err)?).map_err(err)?;
    let issuer = Issuer::from_ca_cert_pem(&ca_pem, ca_key).map_err(err)?;
    let names = local_names();
    // 공인 IP를 직접 받은 컴퓨터처럼 CA가 허용하지 않는 주소는 빼야 한다. 하나라도 있으면 인증서 전체가 거절된다.
    let allowed: Vec<String> = names.iter().filter(|n| n.parse::<IpAddr>().map_or(true, internal)).cloned().collect();
    let mut p = CertificateParams::new(allowed.clone()).map_err(err)?;
    p.distinguished_name.push(DnType::CommonName, "강의도구 서버");
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.use_authority_key_identifier_extension = true;
    // Apple 기기는 직접 설치한 CA의 서버 인증서가 825일을 넘으면 거절한다
    let now = OffsetDateTime::now_utc();
    (p.not_before, p.not_after) = (now - Duration::days(1), now + Duration::days(397));
    let leaf_key = KeyPair::generate().map_err(err)?;
    let leaf = p.signed_by(&leaf_key, &issuer).map_err(err)?;
    Ok(Tls { cert_pem: leaf.pem(), key_pem: leaf_key.serialize_pem(), ca_pem: Some(ca_pem), names: allowed })
}

fn internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local() || (a.octets()[0] == 100 && a.octets()[1] & 0xc0 == 64),
        IpAddr::V6(a) => a.is_loopback() || a.octets()[0] & 0xfe == 0xfc,
    }
}

/// TLS_CERT/TLS_KEY가 있으면 그 인증서를, 없으면 로컬 인증기관을 쓴다
pub fn load(dir: &Path) -> Result<Tls, String> {
    match (std::env::var_os("TLS_CERT"), std::env::var_os("TLS_KEY")) {
        (Some(c), Some(k)) => {
            let read = |p: &std::ffi::OsStr| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.to_string_lossy()));
            Ok(Tls { cert_pem: read(&c)?, key_pem: read(&k)?, ca_pem: None, names: vec![] })
        }
        (None, None) => local(dir),
        _ => Err("TLS_CERT와 TLS_KEY는 함께 정해야 합니다.".into()),
    }
}

pub fn server_config(tls: &Tls) -> Result<Arc<rustls::ServerConfig>, String> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    let certs = CertificateDer::pem_slice_iter(tls.cert_pem.as_bytes()).collect::<Result<Vec<_>, _>>().map_err(err)?;
    let key = PrivateKeyDer::from_pem_slice(tls.key_pem.as_bytes()).map_err(err)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut c = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(err)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(err)?;
    // WebSocket과 "서버 PC에서만" 검사(Host 머리글)가 HTTP/1.1을 전제로 한다
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject};

    /// 브라우저처럼 확인한다: 이 CA를 설치한 기기가 `name`에 접속할 때 인증서를 믿는가
    fn trusted(ca: &str, leaf: &str, name: &str) -> bool {
        use rustls::client::{WebPkiServerVerifier, danger::ServerCertVerifier};
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(ca.as_bytes()).unwrap()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let v = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build().unwrap();
        let cert = CertificateDer::from_pem_slice(leaf.as_bytes()).unwrap();
        v.verify_server_cert(&cert, &[], &ServerName::try_from(name.to_string()).unwrap(), &[], UnixTime::now()).is_ok()
    }

    #[test]
    fn keeps_one_ca_and_only_covers_internal_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let a = local(dir.path()).unwrap();
        let ca = a.ca_pem.clone().unwrap();
        for n in &a.names {
            assert!(trusted(&ca, &a.cert_pem, n), "{n}");
        }
        assert!(!trusted(&ca, &a.cert_pem, "example.com"));
        let b = local(dir.path()).unwrap();
        assert_eq!(b.ca_pem.as_deref(), Some(ca.as_str()), "CA는 다시 켜도 그대로");
        assert!(trusted(&ca, &b.cert_pem, "localhost"));
        assert!(server_config(&b).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.path().join("ca.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // CA 키를 훔쳐도 바깥 사이트 인증서는 통하지 않는다
        let key = KeyPair::from_pem(&std::fs::read_to_string(dir.path().join("ca.key")).unwrap()).unwrap();
        let issuer = Issuer::from_ca_cert_pem(&ca, key).unwrap();
        for bad in ["bank.example.com", "8.8.8.8"] {
            let mut p = CertificateParams::new(vec![bad.to_string()]).unwrap();
            p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let leaf = p.signed_by(&KeyPair::generate().unwrap(), &issuer).unwrap();
            assert!(!trusted(&ca, &leaf.pem(), bad), "{bad}");
        }
    }
}
