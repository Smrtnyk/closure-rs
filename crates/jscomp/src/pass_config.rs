/*
 * Copyright 2009 The Closure Compiler Authors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 382240f:
//   src/com/google/javascript/jscomp/PassConfig.java.

use crate::{compiler_options::CompilerOptions, pass_list_builder::PassListBuilder};
// port: PassConfig#PassConfig (options are owned by each implementor)
pub trait PassConfig: Send {
    fn get_options(&self) -> &CompilerOptions;
    fn as_pass_config(&self) -> &dyn PassConfig;
    fn get_delegate(&self) -> Option<&dyn PassConfig> {
        None
    }
    fn as_default_pass_config(&self) -> Option<&crate::default_pass_config::DefaultPassConfig> {
        None
    }
    // port: PassConfig#getWhitespaceOnlyPasses
    fn get_whitespace_only_passes(&self) -> PassListBuilder {
        PassListBuilder::new(self.get_options().clone())
    }
    // port: PassConfig#getTranspileOnlyPasses
    fn get_transpile_only_passes(&self) -> PassListBuilder {
        PassListBuilder::new(self.get_options().clone())
    }
    // port: PassConfig#getChecks
    fn get_checks(&self) -> PassListBuilder;
    // port: PassConfig#getOptimizations
    fn get_optimizations(&self) -> PassListBuilder;
    // port: PassConfig#getFinalizations
    fn get_finalizations(&self) -> PassListBuilder;
    // port: PassConfig#getBasePassConfig
    fn get_base_pass_config(&self) -> &dyn PassConfig {
        let mut current = self.as_pass_config();
        while let Some(delegate) = current.get_delegate() {
            current = delegate;
        }
        current
    }
}
pub struct PassConfigDelegate {
    delegate: Box<dyn PassConfig>,
    options: CompilerOptions,
}
impl PassConfigDelegate {
    // port: PassConfig.PassConfigDelegate#PassConfigDelegate
    pub fn new(delegate: Box<dyn PassConfig>) -> Self {
        Self {
            options: delegate.get_options().clone(),
            delegate,
        }
    }
}
impl PassConfig for PassConfigDelegate {
    fn get_options(&self) -> &CompilerOptions {
        &self.options
    }
    fn as_pass_config(&self) -> &dyn PassConfig {
        self
    }
    fn get_delegate(&self) -> Option<&dyn PassConfig> {
        Some(&*self.delegate)
    }
    // port: PassConfig.PassConfigDelegate#getWhitespaceOnlyPasses
    fn get_whitespace_only_passes(&self) -> PassListBuilder {
        self.delegate.get_whitespace_only_passes()
    }
    // port: PassConfig.PassConfigDelegate#getChecks
    fn get_checks(&self) -> PassListBuilder {
        self.delegate.get_checks()
    }
    // port: PassConfig.PassConfigDelegate#getOptimizations
    fn get_optimizations(&self) -> PassListBuilder {
        self.delegate.get_optimizations()
    }
    // port: PassConfig.PassConfigDelegate#getFinalizations
    fn get_finalizations(&self) -> PassListBuilder {
        self.delegate.get_finalizations()
    }
    // port: PassConfig.PassConfigDelegate#getTranspileOnlyPasses
    fn get_transpile_only_passes(&self) -> PassListBuilder {
        self.delegate.get_transpile_only_passes()
    }
}
