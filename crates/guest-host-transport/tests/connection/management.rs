use super::*;
use lasper_guest_protocol::managed::{
    self, CommandPreview as WireCommandPreview, ExecutionTimeout as WireExecutionTimeout,
    Inspection, Launch, Status, Tree, INSPECTION_MAX_BYTES,
};
use lasper_guest_protocol::{CommandArgv, ExitReason, PreparationId};
use std::time::Duration;
use tokio::{io::AsyncWriteExt, net::UnixStream};

#[tokio::test]
async fn inspect_decodes_the_shared_protocol_body_into_the_client_api() {
    let broker = BrokerId::new([1; 16]);
    let id = ExecutionId {
        broker,
        preparation: PreparationId::new([2; 16]),
    };
    let argv = CommandArgv::new(&["/bin/sleep", "120"]).unwrap();
    let command = WireCommandPreview::from_argv(&argv).unwrap();
    let inspection = Inspection {
        status: Status {
            preparation: id.preparation,
            launch: Launch::Started,
            primary: None,
            tree: Tree::Stopping,
            reason: Some(ExitReason::ExecutionTimedOut),
        },
        command: Some(command),
        execution_timeout: WireExecutionTimeout::AfterMillis(180_000),
    };
    let mut body = [0; INSPECTION_MAX_BYTES];
    let body_length = inspection.encode_into(&mut body).unwrap();
    let header = managed::response_header(broker, 1);
    let (mut writer, mut reader) = UnixStream::pair().unwrap();

    let (result, write_result) = tokio::join!(read_inspection(&mut reader, id), async {
        writer.write_all(&header).await?;
        writer.write_all(&body[..body_length]).await
    });

    write_result.unwrap();
    let result = result.unwrap().unwrap();
    assert_eq!(result.summary.id, id);
    assert_eq!(result.summary.reason, Some(ExitReason::ExecutionTimedOut));
    assert_eq!(
        result.command,
        Some(CommandPreview {
            arguments: vec!["/bin/sleep".into(), "120".into()],
            truncated: false,
        })
    );
    assert_eq!(
        result.execution_timeout,
        ExecutionTimeout::After(Duration::from_millis(180_000))
    );
}
