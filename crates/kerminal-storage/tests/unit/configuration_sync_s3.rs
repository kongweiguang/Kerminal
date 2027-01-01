//! Unit tests for AWS Signature V4 signing in S3-compatible backends.
//!
//! @author kongweiguang

use super::*;

#[test]
fn sigv4_derivation_matches_aws_official_test_vector() {
    // Official AWS SigV4 example signature vectors verify that signing for S3-compatible services is fully spec-compliant.
    let string_to_sign = "AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/us-east-1/s3/aws4_request\n7344ae5b7ee6c3e7e6b0fe0640412a37625d1fbfff95c48bbb2dc43964946972";
    let sig = compute_sigv4_signature(
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        "20130524",
        "us-east-1",
        string_to_sign,
    );
    assert_eq!(
        sig,
        "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    );
}
