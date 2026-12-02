use super::{projects::Error, proxy, registry};
use rustls::{crypto::ring, sign::CertifiedKey};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject};
use std::{fs, path::Path, sync::OnceLock};
use time::{OffsetDateTime, macros::format_description};
use x509_parser::prelude::{FromDer, X509Certificate, X509Name};

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";
const ROOT_BUNDLES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];
static ROOTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();

pub(super) fn stage(
    directory: &Path,
    domain: &str,
    material: proxy::Material,
) -> Result<registry::Certificate, Error> {
    let mut cert = validate(domain, &material)?;
    cert.r#ref = crate::random_id::uuid_v4().map_err(io_failure)?;
    let path = proxy::material_path(directory, &cert.r#ref)?;
    let bytes = serde_json::to_vec(&material).map_err(|_| Error::Failed("证书文件无效".into()))?;
    if bytes.len() > 128 * 1024 {
        return Err(invalid("证书文件过大"));
    }
    crate::atomic_file::atomic_write(&path, &bytes).map_err(io_failure)?;
    Ok(cert)
}

pub(super) fn remove(directory: &Path, cert: &registry::Certificate) -> Result<(), Error> {
    match fs::remove_file(proxy::material_path(directory, &cert.r#ref)?) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_failure(err)),
    }
}

pub(super) fn validate(
    domain: &str,
    material: &proxy::Material,
) -> Result<registry::Certificate, Error> {
    let roots = ROOTS.get_or_init(|| {
        ROOT_BUNDLES
            .iter()
            .filter_map(|file| fs::read(file).ok())
            .find_map(|bytes| {
                let certs = CertificateDer::pem_slice_iter(&bytes)
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?;
                (!certs.is_empty()).then_some(certs)
            })
            .unwrap_or_default()
    });
    validate_at(domain, material, roots, UnixTime::now())
}

fn validate_at(
    domain: &str,
    material: &proxy::Material,
    roots: &[CertificateDer<'_>],
    now: UnixTime,
) -> Result<registry::Certificate, Error> {
    if material.certificate_pem.encode_utf16().count() > 96 * 1024
        || material.private_key_pem.encode_utf16().count() > 32 * 1024
    {
        return Err(invalid("证书文件过大"));
    }
    let mut body = material.certificate_pem.trim();
    let mut chain = Vec::new();
    while !body.is_empty() {
        let Some(end) = body.find(END).filter(|_| body.starts_with(BEGIN)) else {
            return Err(invalid_material());
        };
        let (block, tail) = body.split_at(end + END.len());
        chain.push(
            CertificateDer::from_pem_slice(block.as_bytes()).map_err(|_| invalid_material())?,
        );
        body = tail.trim_start();
    }
    let (leaf, intermediates) = chain.split_first().ok_or_else(invalid_material)?;
    let parsed = chain
        .iter()
        .map(|der| {
            X509Certificate::from_der(der)
                .ok()
                .filter(|(tail, _)| tail.is_empty())
                .map(|(_, cert)| cert)
                .ok_or_else(invalid_material)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(material.private_key_pem.as_bytes())
        .map_err(|_| invalid_material())?;
    let provider = ring::default_provider();
    let signer = provider
        .key_provider
        .load_private_key(key)
        .map_err(|_| invalid_material())?;
    CertifiedKey::new(vec![leaf.clone()], signer)
        .keys_match()
        .map_err(|_| invalid("证书与私钥不匹配"))?;
    let end_entity = webpki::EndEntityCert::try_from(leaf).map_err(|_| invalid_material())?;
    let name = ServerName::try_from(domain).map_err(|_| invalid("证书 SAN 未覆盖域名"))?;
    end_entity
        .verify_is_valid_for_subject_name(&name)
        .map_err(|_| invalid("证书 SAN 未覆盖域名"))?;
    let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    if parsed.iter().any(|cert| {
        let validity = cert.validity();
        seconds < validity.not_before.timestamp() || seconds >= validity.not_after.timestamp()
    }) {
        return Err(invalid("证书链存在未生效或已过期证书"));
    }
    if !roots.iter().any(|root| root.as_ref() == leaf.as_ref()) {
        let anchors = roots
            .iter()
            .filter_map(|root| webpki::anchor_from_trusted_cert(root).ok())
            .collect::<Vec<_>>();
        end_entity
            .verify_for_usage(
                provider.signature_verification_algorithms.all,
                &anchors,
                intermediates,
                now,
                webpki::KeyUsage::server_auth(),
                None,
                None,
            )
            .map_err(|_| invalid("证书链未能验证到公开可信根，请上传完整证书链"))?;
    }
    let parsed_leaf = &parsed[0];
    let not_after =
        OffsetDateTime::from_unix_timestamp(parsed_leaf.validity().not_after.timestamp())
            .map_err(|_| invalid_material())?
            .format(format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].000Z"
            ))
            .map_err(|_| invalid_material())?;
    let fingerprint256 =
        super::projects::fingerprint(&material.certificate_pem).ok_or_else(invalid_material)?;
    let issuer = issuer_name(parsed_leaf.issuer());
    Ok(registry::Certificate {
        r#ref: String::new(),
        issuer,
        not_after,
        fingerprint256,
    })
}

fn issuer_name(name: &X509Name<'_>) -> String {
    const LABELS: [(&str, &str); 9] = [
        ("2.5.4.5", "SERIALNUMBER"),
        ("2.5.4.3", "CN"),
        ("2.5.4.11", "OU"),
        ("2.5.4.10", "O"),
        ("2.5.4.17", "POSTALCODE"),
        ("2.5.4.9", "STREET"),
        ("2.5.4.7", "L"),
        ("2.5.4.8", "ST"),
        ("2.5.4.6", "C"),
    ];
    let mut named: [Vec<String>; 9] = Default::default();
    let mut other = Vec::new();
    for attribute in name.iter_attributes() {
        let oid = attribute.attr_type().to_id_string();
        let value = String::from_utf8_lossy(attribute.as_slice());
        let escaped = escape_attribute(&value);
        if let Some(index) = LABELS.iter().position(|(known, _)| *known == oid) {
            if index < 2 {
                named[index].clear();
                if value.is_empty() {
                    continue;
                }
            }
            named[index].push(format!("{}={escaped}", LABELS[index].1));
        } else {
            other.push(format!("{oid}={escaped}"));
        }
    }
    named
        .into_iter()
        .filter(|entries| !entries.is_empty())
        .map(|entries| entries.join("+"))
        .chain(other.into_iter().rev())
        .collect::<Vec<_>>()
        .join(",")
}

fn escape_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for (index, ch) in value.char_indices() {
        if matches!(ch, ',' | '+' | '"' | '\\' | '<' | '>' | ';')
            || ch == ' ' && (index == 0 || index == value.len() - 1)
            || ch == '#' && index == 0
        {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn invalid(detail: &str) -> Error {
    Error::Invalid(detail.into())
}

fn invalid_material() -> Error {
    invalid("证书或私钥格式无效")
}

fn io_failure(cause: std::io::Error) -> Error {
    Error::Failed(cause.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn checks_uploaded_key_san_validity_and_trust_before_saving() {
        // The private key belongs only to the leaf signed by this disposable test CA.
        let mut material = proxy::Material {
            certificate_pem: include_str!("certificate_fixtures/leaf.txt").into(),
            private_key_pem: include_str!("certificate_fixtures/fixture-key.txt").into(),
        };
        let roots =
            [
                CertificateDer::from_pem_slice(include_bytes!("certificate_fixtures/root.txt"))
                    .unwrap(),
            ];
        let leaf = CertificateDer::from_pem_slice(material.certificate_pem.as_bytes()).unwrap();
        let (_, parsed) = X509Certificate::from_der(&leaf).unwrap();
        let before = parsed.validity().not_before.timestamp() as u64;
        let after = parsed.validity().not_after.timestamp() as u64;
        let time = |seconds| UnixTime::since_unix_epoch(Duration::from_secs(seconds));
        let cert = validate_at("site.example", &material, &roots, time(before + 1))
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            cert.issuer,
            "CN=Website Test Root,O=Elysian Test Fixtures,C=US"
        );
        assert_eq!(cert.fingerprint256.len(), 95);
        assert!(cert.not_after.ends_with(".000Z"));
        let error = |host, material: &proxy::Material, trusted: &[CertificateDer<'_>], seconds| {
            validate_at(host, material, trusted, time(seconds))
                .err()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            error("other.example", &material, &roots, before + 1),
            "证书 SAN 未覆盖域名"
        );
        assert_eq!(
            error("site.example", &material, &roots, after),
            "证书链存在未生效或已过期证书"
        );
        assert_eq!(
            error("site.example", &material, &[], before + 1),
            "证书链未能验证到公开可信根，请上传完整证书链"
        );
        material.certificate_pem = include_str!("certificate_fixtures/root.txt").into();
        assert_eq!(
            error("site.example", &material, &roots, before + 1),
            "证书与私钥不匹配"
        );
    }
}
