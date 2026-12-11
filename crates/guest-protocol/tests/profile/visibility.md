
```compile_fail,E0624
use lasper_guest_protocol::{protocol_profiles, PrepareRequestFrame};
fn encode(frame: &PrepareRequestFrame<'_>, output: &mut [u8]) {
    protocol_profiles()[0].encode_prepare_frame(frame, output).unwrap();
}
```
