use std::collections::HashSet;

use btls::{
    pkcs12,
    pkey::{PKey, Private},
    x509::{X509, X509Ref},
};

use crate::Error;

/// Represents a private key and X509 cert as a client certificate.
#[derive(Debug, Clone)]
pub struct Identity {
    pub(in crate::tls) pkey: PKey<Private>,
    pub(in crate::tls) cert: X509,
    pub(in crate::tls) chain: Vec<X509>,
}

impl Identity {
    /// Parses a DER-formatted PKCS #12 archive, using the specified password to decrypt the key.
    ///
    /// The archive should contain a leaf certificate and its private key, as well any intermediate
    /// certificates that allow clients to build a chain to a trusted root.
    /// Certificate bags need not be ordered. The private key must match exactly one
    /// distinct certificate. The chain is assembled by issuer and signature, without
    /// including unrelated certificates. Ambiguous identities or issuer chains are errors.
    ///
    /// PKCS #12 archives typically have the file extension `.p12` or `.pfx`, and can be created
    /// with the OpenSSL `pkcs12` tool:
    ///
    /// ```bash
    /// openssl pkcs12 -export -out identity.pfx -inkey key.pem -in cert.pem -certfile chain_certs.pem
    /// ```
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::fs::File;
    /// # use std::io::Read;
    /// # fn pkcs12() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut buf = Vec::new();
    /// File::open("my-ident.pfx")?.read_to_end(&mut buf)?;
    /// let pkcs12 = wreq::Identity::from_pkcs12_der(&buf, "my-privkey-password")?;
    /// # drop(pkcs12);
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_pkcs12_der(buf: &[u8], pass: &str) -> crate::Result<Identity> {
        let parsed = pkcs12::parse(buf, pass).map_err(Error::tls)?;
        let pkey = parsed
            .private_key
            .ok_or_else(|| Error::builder("PKCS#12 has no private key"))?;
        let mut cert = None;
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for candidate in parsed.certificates {
            if !seen.insert(candidate.to_der().map_err(Error::tls)?) {
                continue;
            }
            let public_key = candidate.public_key().map_err(Error::tls)?;
            if pkey.public_eq(&public_key) {
                if cert.replace(candidate).is_some() {
                    return Err(Error::builder(
                        "multiple PKCS#12 certificates match the private key",
                    ));
                }
            } else {
                candidates.push(candidate);
            }
        }
        let cert =
            cert.ok_or_else(|| Error::builder("no PKCS#12 certificate matches the private key"))?;
        let chain = assemble_chain(&cert, candidates)?;
        Ok(Identity { pkey, cert, chain })
    }

    /// Parses a chain of PEM encoded X509 certificates, with the leaf certificate first.
    /// `key` is a PEM encoded PKCS #8 formatted private key for the leaf certificate.
    ///
    /// The certificate chain should contain any intermediate certificates that should be sent to
    /// clients to allow them to build a chain to a trusted root.
    ///
    /// A certificate chain here means a series of PEM encoded certificates concatenated together.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::fs;
    /// # fn pkcs8() -> Result<(), Box<dyn std::error::Error>> {
    /// let cert = fs::read("client.pem")?;
    /// let key = fs::read("key.pem")?;
    /// let pkcs8 = wreq::Identity::from_pkcs8_pem(&cert, &key)?;
    /// # drop(pkcs8);
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_pkcs8_pem(buf: &[u8], key: &[u8]) -> crate::Result<Identity> {
        if !key.starts_with(b"-----BEGIN PRIVATE KEY-----") {
            return Err(Error::builder("expected PKCS#8 PEM"));
        }

        let pkey = PKey::private_key_from_pem(key).map_err(Error::tls)?;
        let mut cert_chain = X509::stack_from_pem(buf).map_err(Error::tls)?.into_iter();
        let cert = cert_chain.next().ok_or_else(|| {
            Error::builder("at least one certificate must be provided to create an identity")
        })?;
        Self::from_parts(pkey, cert, cert_chain.collect())
    }

    /// Construct a client identity from native TLS provider objects.
    ///
    /// The leaf must match the private key. The caller supplies any
    /// intermediates in leaf-to-root order, just as for a PEM certificate
    /// chain. The peer still validates the chain against its trust anchors.
    /// No certificate or private key is serialized or reparsed.
    ///
    /// Use the provider types re-exported by [`crate::tls::backend`] to
    /// ensure that the native types use the same provider revision.
    pub fn from_parts(pkey: PKey<Private>, cert: X509, chain: Vec<X509>) -> crate::Result<Self> {
        let public_key = cert.public_key().map_err(Error::tls)?;
        if !pkey.public_eq(&public_key) {
            return Err(Error::builder(
                "private key does not match the leaf certificate",
            ));
        }
        Ok(Self { pkey, cert, chain })
    }
}

// These are chain construction checks, not a trust decision. The peer
// validates the resulting certificates against its own trust anchors.
fn issued_by(subject: &X509Ref, issuer: &X509Ref) -> crate::Result<bool> {
    if issuer.issued(subject).is_err() {
        return Ok(false);
    }
    let public_key = issuer.public_key().map_err(Error::tls)?;
    subject.verify(&public_key).map_err(Error::tls)
}

fn assemble_chain(leaf: &X509Ref, mut candidates: Vec<X509>) -> crate::Result<Vec<X509>> {
    let mut chain: Vec<X509> = Vec::new();
    loop {
        let subject: &X509Ref = chain.last().map_or(leaf, |cert| cert);
        // A self-signed certificate terminates the path. Do not follow
        // alternative cross-signatures once the presented chain reaches it.
        if let (Some(name), Some(issuer)) = (subject.subject_name(), subject.issuer_name())
            && name.try_cmp(issuer).map_err(Error::tls)?.is_eq()
        {
            let public_key = subject.public_key().map_err(Error::tls)?;
            if subject.verify(&public_key).map_err(Error::tls)? {
                break;
            }
        }
        // Reject cycles rather than returning an apparently complete chain.
        for previous in std::iter::once(leaf)
            .chain(chain.iter().map(|cert| &**cert))
            .take(chain.len())
        {
            if issued_by(subject, previous)? {
                return Err(Error::builder("cyclic PKCS#12 certificate chain"));
            }
        }

        let mut selected = None;
        for (index, candidate) in candidates.iter().enumerate() {
            if issued_by(subject, candidate)? && selected.replace(index).is_some() {
                return Err(Error::builder("ambiguous PKCS#12 certificate chain"));
            }
        }
        let Some(index) = selected else {
            // The archive may intentionally omit the root or other issuers.
            break;
        };
        chain.push(candidates.swap_remove(index));
    }
    Ok(chain)
}

#[cfg(test)]
mod test {
    use btls::{
        asn1::Asn1Time,
        bn::BigNum,
        ec::{EcGroup, EcKey},
        hash::MessageDigest,
        nid::Nid,
        pkcs12::Pkcs12Builder,
        pkey::{PKey, Private},
        sign::Signer,
        stack::Stack,
        x509::{
            X509, X509NameBuilder,
            extension::{BasicConstraints, KeyUsage},
        },
    };

    use super::Identity;

    fn key() -> PKey<Private> {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap()
    }

    fn certificate(
        name: &str,
        key: &PKey<Private>,
        issuer: Option<(&X509, &PKey<Private>)>,
        ca: bool,
        serial: u32,
    ) -> X509 {
        let mut subject = X509NameBuilder::new().unwrap();
        subject.append_entry_by_nid(Nid::COMMONNAME, name).unwrap();
        let subject = subject.build().unwrap();
        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder
            .set_serial_number(&BigNum::from_u32(serial).unwrap().to_asn1_integer().unwrap())
            .unwrap();
        builder.set_subject_name(&subject).unwrap();
        builder
            .set_issuer_name(issuer.map_or(&*subject, |(cert, _)| cert.subject_name().unwrap()))
            .unwrap();
        builder.set_pubkey(key).unwrap();
        builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        builder
            .set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        if ca {
            builder
                .append_extension(&BasicConstraints::new().critical().ca().build().unwrap())
                .unwrap();
            builder
                .append_extension(&KeyUsage::new().critical().key_cert_sign().build().unwrap())
                .unwrap();
        }
        let issuer_key = issuer.map_or(key, |(_, key)| key);
        builder
            .sign(Signer::new_oneshot(MessageDigest::sha256(), issuer_key).unwrap())
            .unwrap()
    }

    #[test]
    fn pkcs12_assembles_only_the_matching_leaf_and_verified_issuers() {
        let root_key = key();
        let root = certificate("root", &root_key, None, true, 1);
        let intermediate_key = key();
        let intermediate = certificate(
            "intermediate",
            &intermediate_key,
            Some((&root, &root_key)),
            true,
            2,
        );
        let leaf_key = key();
        let leaf = certificate(
            "leaf",
            &leaf_key,
            Some((&intermediate, &intermediate_key)),
            false,
            3,
        );
        // Same issuer name, different signing key: must not be sent.
        let unrelated = certificate("intermediate", &key(), None, true, 4);

        let mut bags = Stack::new().unwrap();
        for certificate in [&root, &unrelated, &intermediate, &leaf] {
            bags.push((*certificate).clone()).unwrap();
        }
        let mut builder = Pkcs12Builder::new();
        builder.additional_certificates(bags);
        let archive = builder
            .build("test", None, Some(&leaf_key), Some(&leaf))
            .unwrap();
        let identity = Identity::from_pkcs12_der(&archive, "test").unwrap();
        assert_eq!(identity.cert.to_der().unwrap(), leaf.to_der().unwrap());
        assert_eq!(identity.chain.len(), 2);
        assert_eq!(
            identity.chain[0].to_der().unwrap(),
            intermediate.to_der().unwrap()
        );
        assert_eq!(identity.chain[1].to_der().unwrap(), root.to_der().unwrap());
    }

    #[test]
    fn pkcs12_rejects_multiple_distinct_certificates_for_one_key() {
        let key = key();
        let first = certificate("first", &key, None, false, 1);
        let second = certificate("second", &key, None, false, 2);
        let mut bags = Stack::new().unwrap();
        bags.push(second).unwrap();
        let mut builder = Pkcs12Builder::new();
        builder.additional_certificates(bags);
        let archive = builder
            .build("test", None, Some(&key), Some(&first))
            .unwrap();
        assert!(Identity::from_pkcs12_der(&archive, "test").is_err());
    }

    #[test]
    fn identity_from_pkcs12_der_invalid() {
        Identity::from_pkcs12_der(b"not der", "nope").unwrap_err();
    }

    #[test]
    fn identity_from_pkcs8_pem_invalid() {
        Identity::from_pkcs8_pem(b"not pem", b"not key").unwrap_err();
    }
}
