/// 候选消息的来源。`Legacy` 归零才代表回填补齐（spec §10.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateSource {
    /// 引用表（权威）。
    ReferenceTable,
    /// 老的 `business_id` 单点绑定（过渡期兜底）。
    ///
    /// 🔴 只有**真的走了这条路**才算：文件确实带 `business_id`。
    /// 把「引用表为空」一律记成 legacy，会让正常的 pending 上传也计进来，
    /// 于是这个指标永远归不了零，而它的唯一用途就是「归零 = 回填补齐」。
    LegacyBusinessId,
    /// 文件还没被任何消息引用，也没有 `business_id`——正常的待发送上传。
    PendingUpload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentAccessDecision {
    pub authorized: bool,
    pub source: CandidateSource,
    /// 找到了多少条候选引用（含已失效的）。
    pub candidate_count: usize,
}

/// Denied and missing requests never carry object metadata.
pub enum Access {
    Missing,
    Denied,
    Allowed(CandidateSource, Box<crate::file_upload::FileMetadata>),
}
