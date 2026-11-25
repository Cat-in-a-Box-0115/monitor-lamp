#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicState {
    pub endpoint: String,
    pub muted: bool,
}

pub enum MicCommand {
    Set(bool),
    Toggle { endpoint: String },
}

impl MicCommand {
    pub fn requested_mute(&self, endpoint: &str, read_mute: impl FnOnce() -> Option<bool>) -> Option<bool> {
        match self {
            Self::Set(muted) => Some(*muted),
            Self::Toggle { endpoint: displayed } if displayed == endpoint => read_mute().map(|muted| !muted),
            Self::Toggle { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_toggles_the_displayed_endpoint_using_readback() {
        let click = MicCommand::Toggle { endpoint: "desk mic".into() };
        assert_eq!(click.requested_mute("laptop mic", || panic!("wrong endpoint")), None);
        assert_eq!(click.requested_mute("desk mic", || Some(false)), Some(true));
        assert_eq!(click.requested_mute("desk mic", || Some(true)), Some(false));
        assert_eq!(click.requested_mute("desk mic", || None), None);
        assert_eq!(MicCommand::Set(false).requested_mute("desk mic", || None), Some(false));
    }
}
