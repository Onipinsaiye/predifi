# Isolated short-lived pull-request preview environment (#500).

terraform {
  required_version = ">= 1.5.0"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 5.0"
    }
  }
}

provider "aws" {
  region = var.aws_region

  default_tags {
    tags = {
      Project     = "predifi"
      Environment = "pr-${var.pr_number}"
      Ephemeral   = "true"
      PullRequest = tostring(var.pr_number)
      ManagedBy   = "terraform"
    }
  }
}

variable "aws_region" {
  type    = string
  default = "us-east-1"
}

variable "pr_number" {
  type        = number
  description = "Pull request number used to isolate preview resources."
}

variable "ttl_hours" {
  type        = number
  description = "Maximum lifetime in hours before automated cleanup."
  default     = 48
}

locals {
  preview_prefix = "predifi-pr-${var.pr_number}"
}

output "preview_namespace" {
  description = "Isolated environment prefix for this pull request."
  value       = local.preview_prefix
}

output "ttl_hours" {
  description = "Configured preview TTL in hours."
  value       = var.ttl_hours
}
