// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::comments_of;

#[test]
fn indented_comment_lines_are_counted_as_comments() {
    let block = comments_of("\n    # grouped dependencies\n        \n").expect("indented comment");

    assert_eq!(block.lines.get(), 1);
    assert_eq!(block.text, "\n    # grouped dependencies\n        \n");
}
