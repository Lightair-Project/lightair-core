//! Upload addresses pre-signed for the host's bucket (AWS Signature Version 4 in the query).

use std::time::{Duration, SystemTime};

use super::*;

/// AWS's documentation keys (its published examples use them).
const ACCESS_KEY: &str = "AKIAIOSFODNN7EXAMPLE";
const SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

fn bucket() -> Storage {
    Storage::r2("acc0123", "examplebucket", ACCESS_KEY, SECRET_KEY)
}

#[test]
fn a_presigned_address_carries_the_signature_sigv4_gives() {
    // The expected signature is from an independent SigV4 implementation that reproduces
    // AWS's own published example (GET examplebucket/test.txt, 24 May 2013: aeeed9bb…d404),
    // here for a path-style PUT with a space in the object's name, as R2 takes it.
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_369_353_600); // 2013-05-24T00:00:00Z
    let url = bucket().presign("PUT", "guests/raw-1766325600000/src 7/slot-000003", 21_600, at).unwrap();
    assert_eq!(
        url,
        "https://acc0123.r2.cloudflarestorage.com/examplebucket/guests/raw-1766325600000/src%207/slot-000003\
         ?X-Amz-Algorithm=AWS4-HMAC-SHA256\
         &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fauto%2Fs3%2Faws4_request\
         &X-Amz-Date=20130524T000000Z&X-Amz-Expires=21600&X-Amz-SignedHeaders=host\
         &X-Amz-Signature=ba03c4987351ef1e4cc484591dad95679bd6fca38194c2687bc7c073edff4782"
    );
}

#[test]
fn a_guests_upload_addresses_are_all_on_the_bucket_and_fit_one_control_message() {
    // lightair.app refuses put-urls with an address off the invite's upload origin, and the
    // page's control channel takes messages of at most CONTROL_MAX
    let storage = bucket();
    let origin = storage.origin().unwrap();
    let m = put_urls(&storage, "raw-1766325600000", "src-7", 32).unwrap();
    assert!(m.to_string().len() <= crate::peer::CONTROL_MAX, "{} bytes", m.to_string().len());
    let urls = m["urls"].as_array().unwrap();
    assert!(!urls.is_empty() && urls.len() <= 64, "{} addresses", urls.len());
    for u in urls.iter().chain([&m["manifest"]]) {
        let u = u.as_str().unwrap();
        assert!(u.starts_with(&format!("{origin}/")), "{u}");
        assert!(!u.contains(SECRET_KEY) && !u.contains("wJalrXUtnFEMI%2F"), "the secret is in {u}");
    }
    // the first address is for the slot asked from
    assert!(urls[0].as_str().unwrap().contains("/slot-000032?"), "{}", urls[0]);
}
