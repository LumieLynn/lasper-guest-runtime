use super::BrokerConnection;
use lasper_guest_protocol::extension::{
    ExtensionOffer, ExtensionUnavailable as Decline, NegotiatedExtension, Selection,
};
use std::{fmt, io};
use tokio::time::{timeout_at, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtensionUnavailable {
    NegotiationUnsupported,
    Unsupported,
    Disabled,
    MissingDependencies,
    MissingFeatures,
}

impl From<Decline> for ExtensionUnavailable {
    fn from(reason: Decline) -> Self {
        match reason {
            Decline::Unsupported => Self::Unsupported,
            Decline::Disabled => Self::Disabled,
            Decline::MissingDependencies => Self::MissingDependencies,
            Decline::MissingFeatures => Self::MissingFeatures,
        }
    }
}

impl fmt::Display for ExtensionUnavailable {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::NegotiationUnsupported => "peer cannot negotiate extensions",
            Self::Unsupported => "guest does not recognize this extension",
            Self::Disabled => "guest policy disables this extension",
            Self::MissingDependencies => "extension requires unavailable base capabilities",
            Self::MissingFeatures => "peer lacks required extension capabilities",
        })
    }
}

#[derive(Debug)]
pub enum ExtensionExchangeError {
    Transport(io::Error),
    InvalidExchange,
    Deadline,
}

impl fmt::Display for ExtensionExchangeError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(output, "exchange extension selection: {error}"),
            Self::InvalidExchange => output.write_str("invalid extension exchange"),
            Self::Deadline => output.write_str("extension selection deadline expired"),
        }
    }
}

impl std::error::Error for ExtensionExchangeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum ExtensionSelectError {
    Unavailable(ExtensionUnavailable),
    Exchange(ExtensionExchangeError),
}

impl From<ExtensionExchangeError> for ExtensionSelectError {
    fn from(error: ExtensionExchangeError) -> Self {
        Self::Exchange(error)
    }
}

impl fmt::Display for ExtensionSelectError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(output, "extension unavailable: {reason}"),
            Self::Exchange(error) => error.fmt(output),
        }
    }
}

impl std::error::Error for ExtensionSelectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable(_) => None,
            Self::Exchange(error) => Some(error),
        }
    }
}

impl BrokerConnection {
    /// Returns the extension and capabilities selected on this connection.
    pub fn negotiated_extension(&self) -> Option<NegotiatedExtension> {
        self.session.extension()
    }

    /// Selects the capabilities of an extension before Prepare. A failed
    /// exchange drops the connection.
    pub async fn select_extension(
        mut self,
        offer: ExtensionOffer,
        deadline: Instant,
    ) -> Result<Self, ExtensionSelectError> {
        use ExtensionExchangeError as Exchange;

        let protocol = self.hello().protocol();
        if !protocol.supports_extension_negotiation() {
            return Err(ExtensionSelectError::Unavailable(
                ExtensionUnavailable::NegotiationUnsupported,
            ));
        }
        let request_id = self
            .session
            .next_extension_request_id()
            .map_err(|_| Exchange::InvalidExchange)?;
        let request = offer.request(request_id);
        let (header, payload) = request
            .encode(protocol)
            .map_err(|_| Exchange::InvalidExchange)?;
        if Instant::now() >= deadline {
            return Err(Exchange::Deadline.into());
        }
        let response = timeout_at(deadline, async {
            self.control.send_frame(header, &payload, &[]).await?;
            self.control.receive_frame().await
        })
        .await
        .map_err(|_| Exchange::Deadline)?
        .map_err(Exchange::Transport)?;
        match request.decode_selection(protocol, response.header(), response.payload()) {
            Ok(Selection::Selected(extension)) => {
                self.session
                    .select_extension(request_id, extension)
                    .map_err(|_| Exchange::InvalidExchange)?;
                Ok(self)
            }
            Ok(Selection::Unavailable(reason)) => {
                Err(ExtensionSelectError::Unavailable(reason.into()))
            }
            Err(_) => Err(Exchange::InvalidExchange.into()),
        }
    }
}
