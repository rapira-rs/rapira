variable "IMAGE" {
  default = "ghcr.io/rapira-rs/rapira"
}

variable "VERSION" {
  default = "dev"
}

variable "PHP_MINOR" {
  default = "8.6"
  validation {
    condition     = contains(["8.4", "8.5", "8.6"], PHP_MINOR)
    error_message = "PHP_MINOR must be 8.4, 8.5, or 8.6."
  }
}

variable "PHP_TRIXIE_IMAGE" {
  default = ""
}

variable "PHP_ALPINE_IMAGE" {
  default = ""
}

variable "DISTROLESS_IMAGE" {
  default = "gcr.io/distroless/cc-debian13:nonroot"
}

variable "RUST_TRIXIE_IMAGE" {
  default = "docker.io/library/rust:1-trixie"
}

variable "RUST_ALPINE_IMAGE" {
  default = "docker.io/library/rust:1-alpine"
}

variable "PGO_DIR" {
  default = ""
}

variable "SOURCE_DATE_EPOCH" {
  default = ""
}

variable "PUSH_BY_DIGEST" {
  type    = bool
  default = false
}

function "php_image" {
  params = [suite, minor]
  result = "docker.io/library/php:${minor}-${minor == "8.6" ? "cli" : "zts"}-${suite}"
}

group "default" {
  targets = ["trixie", "distroless", "alpine"]
}

group "debian" {
  targets = ["trixie", "distroless"]
}

target "_common" {
  attest = ["type=provenance,disabled=true"]
  args = SOURCE_DATE_EPOCH != "" ? {
    SOURCE_DATE_EPOCH = SOURCE_DATE_EPOCH
  } : {}
  output = PUSH_BY_DIGEST ? [
    "type=image,name=${IMAGE},push=true,push-by-digest=true,name-canonical=true,oci-mediatypes=true,rewrite-timestamp=true",
  ] : []
}

target "trixie" {
  inherits   = ["_common"]
  context    = "."
  dockerfile = "Dockerfile"
  target     = "runtime"
  args = {
    PHP_IMAGE  = PHP_TRIXIE_IMAGE != "" ? PHP_TRIXIE_IMAGE : php_image("trixie", PHP_MINOR)
    RUST_IMAGE = RUST_TRIXIE_IMAGE
  }
  contexts = PGO_DIR != "" ? {
    pgo = PGO_DIR
  } : {}
  tags = PUSH_BY_DIGEST ? [] : ["${IMAGE}:${VERSION}-php${PHP_MINOR}-trixie"]
}

target "distroless" {
  inherits   = ["_common"]
  context    = "."
  dockerfile = "Dockerfile"
  target     = "runtime-distroless"
  args = {
    PHP_IMAGE        = PHP_TRIXIE_IMAGE != "" ? PHP_TRIXIE_IMAGE : php_image("trixie", PHP_MINOR)
    DISTROLESS_IMAGE = DISTROLESS_IMAGE
    RUST_IMAGE       = RUST_TRIXIE_IMAGE
  }
  contexts = PGO_DIR != "" ? {
    pgo = PGO_DIR
  } : {}
  tags = PUSH_BY_DIGEST ? [] : ["${IMAGE}:${VERSION}-php${PHP_MINOR}-distroless"]
}

target "alpine" {
  inherits   = ["_common"]
  context    = "."
  dockerfile = "alpine.Dockerfile"
  target     = "runtime"
  args = {
    PHP_IMAGE  = PHP_ALPINE_IMAGE != "" ? PHP_ALPINE_IMAGE : php_image("alpine", PHP_MINOR)
    RUST_IMAGE = RUST_ALPINE_IMAGE
  }
  tags = PUSH_BY_DIGEST ? [] : ["${IMAGE}:${VERSION}-php${PHP_MINOR}-alpine"]
}
