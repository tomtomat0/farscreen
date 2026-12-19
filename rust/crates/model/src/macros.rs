//! Enums for the literal unions of TypeScript.

/// The text or number is not one of the values the type has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown value")]
pub struct UnknownValue;

/// A union of string literals.
macro_rules! string_enum {
    ($(#[$meta:meta])* pub enum $Name:ident { $($(#[$variant_meta:meta])* $Variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
        pub enum $Name {
            $($(#[$variant_meta])* #[serde(rename = $text)] $Variant,)+
        }

        impl $Name {
            pub const ALL: &'static [Self] = &[$(Self::$Variant),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$Variant => $text,)+
                }
            }
        }

        impl std::fmt::Display for $Name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(self.as_str())
            }
        }

        impl std::str::FromStr for $Name {
            type Err = $crate::UnknownValue;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($text => Ok(Self::$Variant),)+
                    _ => Err($crate::UnknownValue),
                }
            }
        }

        impl From<$Name> for serde_json::Value {
            fn from(value: $Name) -> Self {
                value.as_str().into()
            }
        }
    };
}

/// A union of whole number literals.
macro_rules! number_enum {
    ($(#[$meta:meta])* pub enum $Name:ident { $($(#[$variant_meta:meta])* $Variant:ident = $number:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
        #[serde(into = "u32", try_from = "f64")]
        pub enum $Name {
            $($(#[$variant_meta])* $Variant = $number,)+
        }

        impl $Name {
            pub const ALL: &'static [Self] = &[$(Self::$Variant),+];

            pub const fn get(self) -> u32 {
                self as u32
            }
        }

        impl From<$Name> for u32 {
            fn from(value: $Name) -> Self {
                value.get()
            }
        }

        impl TryFrom<f64> for $Name {
            type Error = $crate::UnknownValue;

            fn try_from(number: f64) -> Result<Self, Self::Error> {
                Self::ALL
                    .iter()
                    .copied()
                    .find(|value| f64::from(value.get()) == number)
                    .ok_or($crate::UnknownValue)
            }
        }

        impl From<$Name> for serde_json::Value {
            fn from(value: $Name) -> Self {
                value.get().into()
            }
        }
    };
}
