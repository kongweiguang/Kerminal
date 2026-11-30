//! S3 兼容后端 AWS Signature V4 单元测试。
//!
//! @author kongweiguang

use super::*;

#[test]
fn sigv4_derivation_matches_aws_official_test_vector() {
    // AWS SigV4 官方示例签名向量验证，确保 S3 兼容服务签名 100% 规范。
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
