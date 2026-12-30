pub use privchat_internal::file_upload::*;

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [FileType; 5] = [
        FileType::Image,
        FileType::Video,
        FileType::Voice,
        FileType::File,
        FileType::Other,
    ];

    /// 签发 token 用的限额，必须**就是**写入时掐断用的限额。
    ///
    /// 这两处曾经分家（视频 200MB vs 100MB），后果不是「拒绝得不够严」，而是
    /// 「先放进来再掐断」：客户端拿到 token，把 150MB 传了几分钟，才在写入侧失败。
    #[test]
    fn issuing_and_enforcing_read_the_same_limit() {
        for ft in ALL {
            let issued = crate::rpc::file::request_upload_token::max_size_for_type_for_tests(&ft);
            assert_eq!(
                issued as u64,
                ft.max_size_bytes(),
                "{:?}: 签发限额与写入硬顶必须同源",
                ft
            );
        }
    }

    /// body limit 必须高于任何一个业务硬顶。
    ///
    /// 反过来的话，超限文件会在 multipart 解析阶段就被 axum 打回一个 413，
    /// 业务校验根本没机会跑，客户端拿到的错误里没有「哪个类型、超了多少」。
    #[test]
    fn the_body_limit_leaves_room_above_every_business_cap() {
        for ft in ALL {
            assert!(
                (FileType::http_body_limit_bytes() as u64) > ft.max_size_bytes(),
                "{:?}: body limit 必须高于业务硬顶",
                ft
            );
        }
    }

    /// `max_size_bytes_any` 是手写展开的（const fn 里没有迭代器），新增类型时
    /// 编译器不会提醒。这条测试就是那个提醒。
    #[test]
    fn the_hand_rolled_max_actually_covers_every_type() {
        let expected = ALL.iter().map(|ft| ft.max_size_bytes()).max().unwrap();
        assert_eq!(FileType::max_size_bytes_any(), expected);
    }
}
