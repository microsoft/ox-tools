# Homebrew formula for spellotron.
#
# The four `sha256` values below are placeholders. At release time they are read from the sidecar
# that the release workflow publishes next to each archive, one line of which looks like
#
#   `curl -fsSL "$BASE/spellotron-$TARGET.tar.gz.sha256" | cut -d' ' -f1`
#
# where `$BASE` is the release download URL. `brew bump-formula-pr` does the same thing once the
# formula is in a tap, and is what to use after the first submission. See
# spellotron/DISTRIBUTION.md for
# where the formula has to be sent.
class Spellotron < Formula
  desc "Spell checking for source code and prose"
  homepage "https://github.com/microsoft/ox-tools"
  version "0.1.0"
  license "MIT"

  # The archives hold a prebuilt binary, so nothing is compiled here and no C toolchain is needed.
  # Homebrew on Linux runs against the GNU C library, which is why these are the `gnu` targets
  # rather than the `musl` ones.
  on_macos do
    on_arm do
      url "https://github.com/microsoft/ox-tools/releases/download/cargo-spellotron-v0.1.0/spellotron-aarch64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end

    on_intel do
      url "https://github.com/microsoft/ox-tools/releases/download/cargo-spellotron-v0.1.0/spellotron-x86_64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/microsoft/ox-tools/releases/download/cargo-spellotron-v0.1.0/spellotron-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end

    on_intel do
      url "https://github.com/microsoft/ox-tools/releases/download/cargo-spellotron-v0.1.0/spellotron-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
  end

  def install
    bin.install "spellotron"
    generate_completions_from_executable(bin/"spellotron", "completions", shell_parameter_format: :none)
  end

  # The formula installs no dictionary and declares no dependency on one, because the binary
  # carries an en_US word list of its own. Saying what a larger one buys is worth the few lines;
  # implying that one is required would be wrong.
  def caveats
    <<~EOS
      spellotron carries an en_US dictionary, so it works as installed.

      A larger word list gives better answers on technical prose. Put en_US.aff and en_US.dic in
      one of the directories that

        spellotron dict --paths

      lists, or name a directory under `[dictionary] search-paths` in spellotron.toml. Checking a
      dictionary into a repository is what makes a run reproducible across machines.
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/spellotron --version")

    # A two-word dictionary written on the spot, so that the test exercises the whole path from
    # finding a dictionary to reporting a misspelling without depending on what the machine has
    # installed. The count on the first line of a `.dic` is part of the format.
    (testpath/"dictionaries/en_US.aff").write "SET UTF-8\n"
    (testpath/"dictionaries/en_US.dic").write "2\nhello\nworld\n"
    (testpath/"sample.rs").write "// hello wrold\n"

    output = shell_output(
      "#{bin}/spellotron check --no-user-config --search-path #{testpath}/dictionaries " \
      "#{testpath}/sample.rs",
      1,
    )
    assert_match "wrold", output
    assert_match "world", output
  end
end
