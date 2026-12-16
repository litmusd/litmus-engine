use std::num::NonZeroUsize;

/// Logical limits only. No queue topology, allocation or machine-dependent defaults.
#[derive(Debug, PartialEq, Eq)]
pub struct EngineConfig {
    workers: NonZeroUsize,
    inbound: NonZeroUsize,
    outbound: NonZeroUsize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    ZeroWorkerCount,
    ZeroInboundCapacity,
    ZeroOutboundCapacity,
}

impl EngineConfig {
    pub fn new(workers: usize, inbound: usize, outbound: usize) -> Result<Self, ConfigError> {
        Ok(Self {
            workers: NonZeroUsize::new(workers).ok_or(ConfigError::ZeroWorkerCount)?,
            inbound: NonZeroUsize::new(inbound).ok_or(ConfigError::ZeroInboundCapacity)?,
            outbound: NonZeroUsize::new(outbound).ok_or(ConfigError::ZeroOutboundCapacity)?,
        })
    }

    pub fn worker_count(&self) -> usize {
        self.workers.get()
    }
    pub fn inbound_capacity(&self) -> usize {
        self.inbound.get()
    }
    pub fn outbound_capacity(&self) -> usize {
        self.outbound.get()
    }
}

#[test]
fn limits_are_explicit_and_positive() {
    use ConfigError::*;
    assert_eq!(EngineConfig::new(0, 2, 3), Err(ZeroWorkerCount));
    assert_eq!(EngineConfig::new(1, 0, 3), Err(ZeroInboundCapacity));
    assert_eq!(EngineConfig::new(1, 2, 0), Err(ZeroOutboundCapacity));
    let c = EngineConfig::new(1, 2, 3).unwrap();
    assert_eq!(
        (
            c.worker_count(),
            c.inbound_capacity(),
            c.outbound_capacity()
        ),
        (1, 2, 3)
    );
}
