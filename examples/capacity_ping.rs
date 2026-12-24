//! Generate the wire fixture with the actual protocol and transport codecs.
fn main() {
    let body = privchat_protocol::encode_message(&privchat_protocol::protocol::PingRequest::new())
        .expect("encode ping");
    let mut packet = msgtrans::Packet::request(1, body);
    packet.set_biz_type(privchat_protocol::protocol::MessageType::PingRequest as u8);
    for byte in packet.try_encode().expect("encode frame") {
        print!("{byte:02x}");
    }
    println!();
}
