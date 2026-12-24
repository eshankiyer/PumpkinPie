use pumpkin_data::translation;
use pumpkin_util::math::vector3::{Axis, Vector3};

use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::CommandErrorType;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

pub const ERROR_INVALID_SWIZZLE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENTS_SWIZZLE_INVALID,
    translation::java::ARGUMENTS_SWIZZLE_INVALID,
);

/// The set of coordinate axes selected by a parsed swizzle argument.
///
/// Mirrors vanilla's `EnumSet<Direction.Axis>` result
/// (`net/minecraft/commands/arguments/coordinates/SwizzleArgument.java:15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Swizzle {
    pub x: bool,
    pub y: bool,
    pub z: bool,
}

impl Swizzle {
    /// Returns whether the given [`Axis`] is part of this set.
    #[must_use]
    pub const fn contains(&self, axis: Axis) -> bool {
        match axis {
            Axis::X => self.x,
            Axis::Y => self.y,
            Axis::Z => self.z,
        }
    }

    const fn with_axis(mut self, axis: Axis) -> Self {
        match axis {
            Axis::X => self.x = true,
            Axis::Y => self.y = true,
            Axis::Z => self.z = true,
        }
        self
    }

    /// Floors the selected axes of `pos`, as vanilla `Vec3.align(EnumSet<Axis>)` does.
    #[must_use]
    pub const fn align(&self, pos: Vector3<f64>) -> Vector3<f64> {
        Vector3::new(
            if self.x { pos.x.floor() } else { pos.x },
            if self.y { pos.y.floor() } else { pos.y },
            if self.z { pos.z.floor() } else { pos.z },
        )
    }
}

/// An argument type parsing a combination of axis letters (`x`, `y`, `z`), e.g. `xyz`.
///
/// Ported from vanilla `SwizzleArgument`
/// (`net/minecraft/commands/arguments/coordinates/SwizzleArgument.java:15-53`).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct SwizzleArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for SwizzleArgumentType {
    type Item = Swizzle;

    /// Vanilla `SwizzleArgument.parse`
    /// (`net/minecraft/commands/arguments/coordinates/SwizzleArgument.java:27-47`):
    /// reads axis characters until whitespace/end and rejects unknown or duplicate
    /// axes with `arguments.swizzle.invalid`. An empty set is accepted, as in vanilla.
    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let mut swizzle = Swizzle::default();

        while reader.can_read_char() && reader.peek() != Some(' ') {
            let axis = match reader.read() {
                Some('x') => Axis::X,
                Some('y') => Axis::Y,
                Some('z') => Axis::Z,
                _ => return Err(ERROR_INVALID_SWIZZLE.create(reader)),
            };

            if swizzle.contains(axis) {
                return Err(ERROR_INVALID_SWIZZLE.create(reader));
            }

            swizzle = swizzle.with_axis(axis);
        }

        Ok(swizzle)
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::Swizzle
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        builder.build()
    }

    fn examples(&self) -> Vec<String> {
        examples!("xyz", "x")
    }
}

impl SwizzleArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<Swizzle, CommandSyntaxError> {
        Ok(*context.get_argument::<Swizzle>(name)?)
    }
}

#[cfg(test)]
mod test {
    use super::{ERROR_INVALID_SWIZZLE, Swizzle, SwizzleArgumentType};
    use crate::{
        argument_types::argument_type::ArgumentType, source::DummySource,
        string_reader::StringReader,
    };
    use pumpkin_util::math::vector3::{Axis, Vector3};

    #[test]
    fn parse_swizzle() {
        let mut reader = StringReader::new("xyz");
        let axes = ArgumentType::<DummySource>::parse(&SwizzleArgumentType, &mut reader).unwrap();
        assert!(axes.contains(Axis::X));
        assert!(axes.contains(Axis::Y));
        assert!(axes.contains(Axis::Z));

        let mut reader = StringReader::new("x ");
        let axes = ArgumentType::<DummySource>::parse(&SwizzleArgumentType, &mut reader).unwrap();
        assert!(axes.contains(Axis::X));
        assert!(!axes.contains(Axis::Y));
        assert!(!axes.contains(Axis::Z));

        // Vanilla stops at the space without consuming it
        // (`SwizzleArgument.java:30`).
        assert_eq!(reader.cursor(), 1);
    }

    #[test]
    fn parse_swizzle_errors() {
        // Duplicate axes are rejected (`SwizzleArgument.java:39-41`).
        let mut reader = StringReader::new("xx");
        let error =
            ArgumentType::<DummySource>::parse(&SwizzleArgumentType, &mut reader).unwrap_err();
        let expected: &'static dyn crate::errors::error_types::AnyCommandErrorType =
            &ERROR_INVALID_SWIZZLE;
        assert_eq!(error.error_type, expected);

        // Unknown letters are rejected (`SwizzleArgument.java:33-37`).
        let mut reader = StringReader::new("w");
        assert!(ArgumentType::<DummySource>::parse(&SwizzleArgumentType, &mut reader).is_err());
    }

    #[test]
    fn default_axes_are_empty() {
        assert_eq!(
            Swizzle::default(),
            Swizzle {
                x: false,
                y: false,
                z: false
            }
        );
    }

    #[test]
    fn align_floors_only_selected_axes() {
        let swizzle = Swizzle {
            x: true,
            y: false,
            z: true,
        };
        let aligned = swizzle.align(Vector3::new(1.7, -2.3, -0.5));
        assert_eq!(aligned, Vector3::new(1.0, -2.3, -1.0));
    }
}
