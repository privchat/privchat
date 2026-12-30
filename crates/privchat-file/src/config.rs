use serde::{Deserialize, Serialize};

/// 单个存储源（storage_source_id）配置：无 region 字段，按 default_storage_source_id 选择
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileStorageSourceConfig {
    /// 存储源 ID，与数据库 privchat_file_uploads.storage_source_id 对应（0=本地，1/2=其他数据中心等）
    pub id: u32,
    /// 存储类型：local / file_node（独立 File 的只读 URL 映射）/ s3（s3 兼容 Garage/MinIO/AWS/阿里云 OSS/腾讯云 COS 等）
    #[serde(default = "default_storage_type")]
    pub storage_type: String,
    /// 本地存储根目录（storage_type=local 时必填）
    #[serde(default)]
    pub storage_root: String,
    /// 该存储源的文件访问基础 URL（用于生成 file_url；local 与 s3 均需配置）
    pub base_url: Option<String>,
    // ---------- S3 兼容存储（storage_type=s3 时必填）----------
    /// 节点/Endpoint，如 oss-cn-hongkong.aliyuncs.com（不含协议，代码中会补 https://）
    pub endpoint: Option<String>,
    /// 桶名，如 privchat
    pub bucket: Option<String>,
    /// AccessKey（敏感，建议用环境变量覆盖）
    pub access_key_id: Option<String>,
    /// AccessSecret（敏感，建议用环境变量覆盖）
    pub secret_access_key: Option<String>,
    /// 桶内存储目录前缀，不填或空则使用桶根目录；填则 object key = path_prefix/file_path
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// S3 直传显式开关（RESUMABLE §8.2）：目前唯一合法值 `"s3_multipart_v1"`，
    /// 默认不开。🔴 不能以 `storage_type = "s3"` 直接判定可直传：各 S3 兼容后端在
    /// 预签名/checksum/条件写行为上不完全一致，必须显式开启并过集成门禁。
    #[serde(default)]
    pub direct_upload: Option<String>,
    /// SigV4 签名用的 region（仅 direct_upload 开启时需要；未填默认 us-east-1，
    /// 自建 MinIO/Garage 一般任意值可过）。
    #[serde(default)]
    pub region: Option<String>,
    /// 🔴 第二十八轮：S3 寻址方式。不填或 `"path"` = path-style
    /// `{endpoint}/{bucket}/{key}`（自建 MinIO/Garage）；`"virtual"` = 虚拟主机寻址
    /// `{scheme}://{bucket}.{host}/{key}`——腾讯云 COS 明确禁止 path-style
    /// （PathStyleDomainForbidden），必须显式配 virtual。其他值启动期报错（fail-fast）。
    #[serde(default)]
    pub addressing_style: Option<String>,
}

pub fn default_storage_type() -> String {
    "local".to_string()
}
