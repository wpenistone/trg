/// Where a number came from.
///
/// Measured was read on the host. Derived was computed here. Absent was
/// never observed, and absent is not zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Provenance {
    /// Read on the host. This was not computed here.
    Measured,
    /// Computed from other readings. This was not a fresh host reading.
    Derived,
    /// Never observed. Absent is not zero.
    Absent,
}

/// A scalar with its [`Provenance`].
///
/// Absent is not zero. A non-finite input is stored as absent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quantity {
    value: f64,
    provenance: Provenance,
}

impl Quantity {
    /// A host measurement.
    ///
    /// Non-finite input is [`Quantity::absent`]. That stored value is not zero.
    pub fn measured(value: f64) -> Self {
        Self::from(value, Provenance::Measured)
    }

    /// A number computed from other readings.
    ///
    /// Non-finite input is [`Quantity::absent`]. Derived is not a host measurement.
    pub fn derived(value: f64) -> Self {
        Self::from(value, Provenance::Derived)
    }

    /// No observation.
    ///
    /// Absent is not zero. This is distinct from [`Quantity::measured`] of `0.0`.
    pub fn absent() -> Self {
        Self {
            value: 0.0,
            provenance: Provenance::Absent,
        }
    }

    /// Where this number came from.
    ///
    /// The tag is the provenance. It does not turn an absent quantity into zero.
    pub fn provenance(self) -> Provenance {
        self.provenance
    }

    /// Whether [`Quantity::get`] returns a number.
    ///
    /// False means absent or non-finite. It does not mean the quantity is zero.
    pub fn is_present(self) -> bool {
        self.get().is_some()
    }

    /// The finite number when this was measured or derived.
    ///
    /// Absent and non-finite stay unknown. They are not returned as zero.
    pub fn get(self) -> Option<f64> {
        match self.provenance {
            Provenance::Absent => None,
            Provenance::Measured | Provenance::Derived => {
                self.value.is_finite().then_some(self.value)
            }
        }
    }

    fn from(value: f64, provenance: Provenance) -> Self {
        if value.is_finite() {
            Self { value, provenance }
        } else {
            Self::absent()
        }
    }
}

impl From<f64> for Quantity {
    /// A measured quantity.
    ///
    /// Non-finite input is absent. Absent is not zero.
    fn from(value: f64) -> Self {
        Self::measured(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_is_not_zero_and_non_finite_is_absent() {
        assert_eq!(Quantity::absent().get(), None);
        assert_eq!(Quantity::absent().provenance(), Provenance::Absent);
        assert_eq!(Quantity::measured(0.0).get(), Some(0.0));
        assert_ne!(Quantity::measured(0.0), Quantity::absent());
        assert_eq!(
            Quantity::measured(f64::NAN).provenance(),
            Provenance::Absent
        );
        assert_eq!(Quantity::derived(f64::INFINITY).get(), None);
        assert_eq!(
            Quantity::measured(f64::NEG_INFINITY).provenance(),
            Provenance::Absent
        );
    }
}
