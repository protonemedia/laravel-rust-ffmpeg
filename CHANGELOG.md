# Changelog

<a name="unreleased"></a>

## Unreleased

- Chain encoding settings directly after `MediaService::from_default` or `from_disk` for immediate and queued exports.
- Prepare output settings with `Output::default`. Pass them to `with_output` for local exports, call `to_disk` for named-disk compositions, or use `into_recipe` to build a reusable queue recipe.
