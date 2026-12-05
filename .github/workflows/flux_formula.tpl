class Flux < Formula
  desc "MCP server for AI administration of a Niello OS desktop"
  homepage "https://github.com/Akinus21/flux"
  version "{{VERSION}}"
  url "{{URL}}"
  sha256 "{{SHA256}}"

  def install
    bin.install "flux"
  end

  service do
    run [opt_bin/"flux"]
    keep_alive true
    log_path var/"log/flux.log"
    error_log_path var/"log/flux.log"
  end

  test do
    assert_predicate bin/"flux", :executable?
  end
end
